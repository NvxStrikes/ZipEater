// ZipEater Tauri GUI — plain JS, no framework, no bundler.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const { open } = window.__TAURI__.dialog;

const SEGMENT_COUNT = 28;

const state = {
  zipPath: null,
  zipSize: 0,
  outputDir: null,
  mode: "safe", // "safe" | "shrink"
  autoHuge: false,
  autoHugeReason: "",
  resumeInfo: null,
  running: false,
  previousScreen: "screen-pick",
};

const $ = (id) => document.getElementById(id);

function showScreen(id) {
  const current = document.querySelector(".screen.active");
  if (current && current.id !== "screen-about" && id === "screen-about") {
    state.previousScreen = current.id;
  }
  document.querySelectorAll(".screen").forEach((s) => s.classList.remove("active"));
  $(id).classList.add("active");
}

function baseName(path) {
  if (!path) return "";
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

function formatBytes(bytes) {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let idx = 0;
  let val = bytes;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx += 1;
  }
  return `${val >= 10 || idx === 0 ? val.toFixed(0) : val.toFixed(1)} ${units[idx]}`;
}

function buildSegments() {
  const host = $("prog-segments");
  host.innerHTML = "";
  for (let i = 0; i < SEGMENT_COUNT; i++) {
    const seg = document.createElement("div");
    seg.className = "seg";
    host.appendChild(seg);
  }
}

function setProgress(pct, detail, verb) {
  const clamped = Math.max(0, Math.min(100, Math.round(pct)));
  $("prog-percent").textContent = `${clamped}%`;
  const filled = Math.round((clamped / 100) * SEGMENT_COUNT);
  const segs = $("prog-segments").children;
  for (let i = 0; i < segs.length; i++) {
    segs[i].classList.toggle("done", i < filled);
  }
  if (detail !== undefined) $("prog-detail").textContent = detail;
  if (verb !== undefined) $("prog-verb").textContent = verb;
}

function updateExtractButton() {
  $("btn-extract").disabled = !(state.zipPath && state.outputDir);
}

function setMode(mode) {
  state.mode = mode;
  $("mode-safe").classList.toggle("selected", mode === "safe");
  $("mode-safe").setAttribute("aria-checked", mode === "safe" ? "true" : "false");
  $("mode-shrink").classList.toggle("selected", mode === "shrink");
  $("mode-shrink").setAttribute("aria-checked", mode === "shrink" ? "true" : "false");
}

function showResult({ titleMuted, titleBright, body, callout, primaryLabel, onPrimary, secondaryLabel, onSecondary }) {
  state.running = false;
  $("result-title").innerHTML = `<span class="muted">${titleMuted}</span> <strong class="bright">${titleBright}</strong>`;
  $("result-body").textContent = body;

  const calloutEl = $("result-callout");
  if (callout) {
    calloutEl.textContent = callout;
    calloutEl.classList.remove("hidden");
  } else {
    calloutEl.classList.add("hidden");
  }

  const secBtn = $("btn-result-secondary");
  if (secondaryLabel && onSecondary) {
    secBtn.textContent = secondaryLabel;
    secBtn.onclick = onSecondary;
    secBtn.classList.remove("hidden");
  } else {
    secBtn.classList.add("hidden");
  }

  const priBtn = $("btn-result-primary");
  priBtn.textContent = primaryLabel;
  priBtn.onclick = onPrimary;

  showScreen("screen-result");
}

async function pickZipFile() {
  const picked = await open({
    multiple: false,
    filters: [{ name: "ZIP or Journal", extensions: ["zip", "journal"] }],
  });
  if (!picked || typeof picked !== "string") return;

  $("pick-inline-error").classList.add("hidden");

  try {
    const inspection = await invoke("inspect_selected_path", { path: picked });

    if (inspection.kind === "unfinished_journal") {
      state.resumeInfo = inspection;
      const name = baseName(inspection.zip_path);
      $("resume-subtitle").textContent =
        `${name} was stopped partway. ${inspection.remaining_entries} of ${inspection.total_entries} files are still inside it.`;
      $("resume-out-display").textContent = inspection.output_dir;
      showScreen("screen-resume");
      return;
    }

    if (inspection.kind === "finished_journal") {
      const outDir = inspection.output_dir || "";
      const name = baseName(inspection.zip_path);
      showResult({
        titleMuted: "Already",
        titleBright: "extracted",
        body: `${name} already finished extracting (${inspection.total_entries} item(s) completed).`,
        primaryLabel: "Open folder",
        onPrimary: async () => {
          if (outDir) await invoke("open_folder", { path: outDir }).catch(() => {});
        },
        secondaryLabel: "Pick another",
        onSecondary: () => showScreen("screen-pick"),
      });
      return;
    }

    state.zipPath = inspection.zip_path;
    state.zipSize = inspection.zip_size || 0;
    const display = `${baseName(state.zipPath)}, ${formatBytes(state.zipSize)}`;
    $("pick-zip-display").textContent = display;
    $("pick-zip-display").classList.remove("placeholder");

    if (!state.outputDir && inspection.suggested_output_dir) {
      state.outputDir = inspection.suggested_output_dir;
      $("pick-out-display").textContent = state.outputDir;
      $("pick-out-display").classList.remove("placeholder");
    }

    updateExtractButton();
  } catch (err) {
    $("pick-inline-error").textContent = String(err);
    $("pick-inline-error").classList.remove("hidden");
  }
}

async function pickOutputFolder() {
  const picked = await open({ directory: true, multiple: false });
  if (!picked || typeof picked !== "string") return;
  state.outputDir = picked;
  $("pick-out-display").textContent = picked;
  $("pick-out-display").classList.remove("placeholder");
  $("pick-inline-error").classList.add("hidden");
  updateExtractButton();
}

async function pickAnotherFolderAndRetrySafe() {
  const picked = await open({ directory: true, multiple: false });
  if (!picked || typeof picked !== "string") return;
  state.outputDir = picked;
  $("pick-out-display").textContent = picked;
  $("pick-out-display").classList.remove("placeholder");
  await startSafeExtract();
}

async function startSafeExtract() {
  state.running = true;
  $("prog-zip-name").textContent = baseName(state.zipPath);
  $("prog-helper").textContent = "Stopping is safe. Your ZIP file will not be changed.";
  $("btn-stop").disabled = false;
  $("btn-stop").textContent = "Stop safely";
  setProgress(0, "Checking archive...", "Extracting");
  showScreen("screen-progress");

  try {
    await invoke("start_extract", {
      zipPath: state.zipPath,
      outputDir: state.outputDir,
    });
  } catch (err) {
    showResult({
      titleMuted: "Could not",
      titleBright: "start",
      body: String(err),
      primaryLabel: "Go back",
      onPrimary: () => showScreen("screen-pick"),
    });
  }
}

async function prepareShrinkWarning() {
  $("pick-inline-error").classList.add("hidden");
  state.autoHuge = false;
  state.autoHugeReason = "";
  $("warn-auto-huge").classList.add("hidden");

  try {
    const check = await invoke("check_shrink_plan", {
      zipPath: state.zipPath,
      outputDir: state.outputDir,
    });

    if (check.decision === "use_huge") {
      state.autoHuge = true;
      state.autoHugeReason = check.reason;
      $("warn-auto-huge").textContent =
        `Huge-file mode will be turned on automatically (NTFS hole punching for Stored files). ${check.reason}`;
      $("warn-auto-huge").classList.remove("hidden");
    } else if (check.decision === "insufficient_space") {
      $("pick-inline-error").textContent = check.reason;
      $("pick-inline-error").classList.remove("hidden");
      return;
    }

    $("warn-zip-name").textContent = baseName(state.zipPath);
    $("chk-backup").checked = false;
    $("btn-warn-start").disabled = true;
    showScreen("screen-warning");
  } catch (err) {
    $("pick-inline-error").textContent = String(err);
    $("pick-inline-error").classList.remove("hidden");
  }
}

async function startShrinkRun() {
  state.running = true;
  $("prog-zip-name").textContent = baseName(state.zipPath);
  $("prog-helper").textContent =
    "Stopping is safe and you can resume later. Don't delete any files ZipEater made.";
  $("btn-stop").disabled = false;
  $("btn-stop").textContent = "Stop safely";
  setProgress(0, "Checking archive and disk space...", "Extracting");
  showScreen("screen-progress");

  try {
    await invoke("start_shrink", {
      zipPath: state.zipPath,
      outputDir: state.outputDir,
      useHuge: state.autoHuge,
    });
  } catch (err) {
    showResult({
      titleMuted: "Could not",
      titleBright: "start shrink",
      body: String(err),
      primaryLabel: "Go back",
      onPrimary: () => showScreen("screen-pick"),
    });
  }
}

async function startResumeRun() {
  if (!state.resumeInfo) return;
  state.running = true;
  $("prog-zip-name").textContent = baseName(state.resumeInfo.zip_path);
  $("prog-helper").textContent =
    "Stopping is safe and you can resume again later. Don't delete any files ZipEater made.";
  $("btn-stop").disabled = false;
  $("btn-stop").textContent = "Stop safely";
  setProgress(0, "Verifying ZIP and journal...", "Resuming");
  showScreen("screen-progress");

  try {
    await invoke("start_resume", {
      journalPath: state.resumeInfo.journal_path,
    });
  } catch (err) {
    showResult({
      titleMuted: "Could not",
      titleBright: "resume",
      body: String(err),
      primaryLabel: "Go back",
      onPrimary: () => showScreen("screen-pick"),
    });
  }
}

async function bindEvents() {
  buildSegments();

  $("btn-about").addEventListener("click", () => {
    const active = document.querySelector(".screen.active");
    if (active && active.id === "screen-about") {
      showScreen(state.previousScreen || "screen-pick");
    } else if (!state.running) {
      showScreen("screen-about");
    }
  });
  $("btn-pick-about").addEventListener("click", () => {
    if (!state.running) showScreen("screen-about");
  });
  $("btn-about-back").addEventListener("click", () => {
    showScreen(state.previousScreen || "screen-pick");
  });
  $("btn-about-github").addEventListener("click", async () => {
    await invoke("open_external_url", { url: "https://github.com/NvxStrikes/ZipEater" }).catch(() => {});
  });
  $("btn-about-coffee").addEventListener("click", async () => {
    await invoke("open_external_url", { url: "https://novastrikes.gumroad.com/coffee" }).catch(() => {});
  });

  $("btn-choose-zip").addEventListener("click", pickZipFile);
  $("btn-choose-out").addEventListener("click", pickOutputFolder);
  $("mode-safe").addEventListener("click", () => setMode("safe"));
  $("mode-shrink").addEventListener("click", () => setMode("shrink"));

  $("btn-extract").addEventListener("click", () => {
    if (state.mode === "safe") {
      startSafeExtract();
    } else {
      prepareShrinkWarning();
    }
  });

  $("chk-backup").addEventListener("change", (e) => {
    $("btn-warn-start").disabled = !e.target.checked;
  });
  $("btn-warn-back").addEventListener("click", () => showScreen("screen-pick"));
  $("btn-warn-start").addEventListener("click", startShrinkRun);

  $("btn-resume-open").addEventListener("click", async () => {
    if (state.resumeInfo?.output_dir) {
      await invoke("open_folder", { path: state.resumeInfo.output_dir }).catch(() => {});
    }
  });
  $("btn-resume-later").addEventListener("click", () => showScreen("screen-pick"));
  $("btn-resume-start").addEventListener("click", startResumeRun);

  $("btn-stop").addEventListener("click", async () => {
    $("btn-stop").disabled = true;
    $("btn-stop").textContent = "Stopping safely...";
    await invoke("request_stop").catch(() => {});
  });

  await listen("zipeater-progress", (e) => {
    const ev = e.payload;
    if (!ev) return;

    if (ev.event === "phase_changed") {
      const labelMap = {
        scanning: "Scanning",
        validating: "Checking",
        pre_verifying_crc: "Verifying",
        extracting: "Extracting",
        truncating: "Shrinking",
        punching: "Freeing space",
        resuming: "Resuming",
        done: "Finished",
        stopped: "Stopped",
      };
      $("prog-verb").textContent = labelMap[ev.phase] || "Extracting";
    } else if (ev.event === "entry_started") {
      setProgress(undefined, `Starting ${ev.name}...`);
    } else if (ev.event === "chunk_progress") {
      const pct = ev.total_bytes_total > 0 ? (ev.total_bytes_done / ev.total_bytes_total) * 100 : 0;
      const detail = `${formatBytes(ev.total_bytes_done)} of ${formatBytes(ev.total_bytes_total)}, now ${baseName(ev.entry_name)}`;
      setProgress(pct, detail);
    } else if (ev.event === "entry_completed") {
      const pct = ev.total > 0 ? (ev.index / ev.total) * 100 : 100;
      setProgress(pct, `Finished ${baseName(ev.name)}`);
    }
  });

  await listen("zipeater-finished", (e) => {
    const res = e.payload;
    if (res.kind === "success") {
      const outDir = res.output_dir || state.outputDir;
      const body =
        res.mode === "resume" && res.total_files != null
          ? `Extracted ${res.files_extracted} file(s) this run (${res.total_files} total, ${formatBytes(res.bytes_written)} written).`
          : `Extracted ${res.files_extracted} file(s) (${formatBytes(res.bytes_written)}).`;
      showResult({
        titleMuted: "All",
        titleBright: "done!",
        body,
        primaryLabel: "Open folder",
        onPrimary: async () => {
          await invoke("open_folder", { path: outDir }).catch(() => {});
        },
        secondaryLabel: "Extract another",
        onSecondary: () => showScreen("screen-pick"),
      });
    } else if (res.kind === "stopped_safe") {
      if (res.mode === "safe") {
        showResult({
          titleMuted: "Extraction",
          titleBright: "stopped",
          body: "Your ZIP file was not changed. Any unfinished temporary file was removed. Some files extracted earlier may already be in that folder, so pick another folder to extract cleanly without overwriting anything.",
          primaryLabel: "Choose another folder",
          onPrimary: pickAnotherFolderAndRetrySafe,
          secondaryLabel: "Start over",
          onSecondary: () => showScreen("screen-pick"),
        });
      } else {
        showResult({
          titleMuted: "Stopped",
          titleBright: "safely",
          body: res.message,
          callout: res.journal_path
            ? `Don't delete the ZIP, the journal file, or any .tmp file in that folder.\nJournal: ${res.journal_path}`
            : null,
          primaryLabel: res.journal_path ? "Resume later" : "Go back",
          onPrimary: () => showScreen("screen-pick"),
        });
      }
    } else if (res.kind === "existing_files") {
      showResult({
        titleMuted: "Folder already has",
        titleBright: "files",
        body: res.message,
        primaryLabel: "Choose another folder",
        onPrimary: pickAnotherFolderAndRetrySafe,
        secondaryLabel: "Go back",
        onSecondary: () => showScreen("screen-pick"),
      });
    } else {
      showResult({
        titleMuted: "Something went",
        titleBright: "wrong",
        body: res.message,
        callout: res.journal_path
          ? `Don't delete the ZIP, the journal file, or any .tmp file in that folder.\nJournal: ${res.journal_path}`
          : null,
        primaryLabel: "Go back",
        onPrimary: () => showScreen("screen-pick"),
      });
    }
  });
}

bindEvents();
