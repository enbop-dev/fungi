"use strict";
const root = document.querySelector("#terminal");
const term = new Terminal({
  convertEol: true, cursorBlink: true, scrollback: 500, lineHeight: 1.22,
  fontFamily: 'ui-monospace, "Liberation Mono", monospace',
  fontSize: innerWidth < 600 ? 14 : 20,
  theme: {background: "#0e151b", foreground: "#e0edf4", cursor: "#77e4ba",
          green: "#77e4ba", yellow: "#ffcf95", cyan: "#84ccff"}
});
const fit = new FitAddon.FitAddon();
term.loadAddon(fit);
term.open(root);
fit.fit();
new ResizeObserver(() => fit.fit()).observe(root);

const promptLabel = "fungi $ ";
const promptText = "\x1b[32m" + promptLabel + "\x1b[0m";
const lines = [];
let pos = 0, line = "", active;

function ready() {
  root.dataset.busy = "false";
  term.write(promptText);
  term.focus();
}

function redraw(next) {
  // Input is printable ASCII. At the right margin xterm defers wrapping
  // until it receives the next character.
  const rows = Math.floor((promptLabel.length + line.length - 1) / term.cols);
  const up = rows > 0 ? "\x1b[" + rows + "A" : "";
  line = next;
  term.write("\r" + up + "\x1b[J" + promptText + line);
}

function stop() {
  if (active) {
    active.abort();
  } else {
    line = "";
    pos = lines.length;
    term.writeln("^C");
    ready();
  }
}

async function submit() {
  term.writeln("");
  if (!line.trim()) {
    line = "";
    return ready();
  }
  if (line.trim() === "exit") {
    term.options.disableStdin = true;
    term.write("\x1b[?25l[closed]");
    root.dataset.busy = "closed";
    return;
  }
  const body = line;
  line = "";
  lines.push(body);
  if (lines.length > 50) lines.shift();
  pos = lines.length;
  active = new AbortController();
  root.dataset.busy = "true";
  try {
    const reply = await fetch("/run", {
      method: "POST", body, signal: active.signal, credentials: "omit",
      redirect: "error", mode: "same-origin",
      headers: {"Content-Type": "text/plain", "X-Fungi-Terminal": "1"}
    });
    // Never allow files or command replies to send terminal control sequences.
    const text = (await reply.text()).replace(/[^\x20-\x7e\n]/g, "?");
    if (reply.ok) {
      if (text) term.write(text.endsWith("\n") ? text : text + "\n");
      term.writeln("\x1b[36m[exit 0]\x1b[0m");
    } else {
      term.writeln("\x1b[33m[" + text + "]\x1b[0m");
    }
  } catch (error) {
    term.writeln(error.name === "AbortError" ? "^C [cancel requested]" : "[connection lost]");
  } finally {
    active = undefined;
    ready();
  }
}

term.onData(data => {
  if (data === "\x03") return stop();
  if (active) return;
  if (data === "\r") return submit();
  if (data === "\x7f" && line) {
    redraw(line.slice(0, -1));
  } else if (data === "\x1b[A" || data === "\x1b[B") {
    pos = Math.min(lines.length, Math.max(0, pos + (data.endsWith("A") ? -1 : 1)));
    redraw(lines[pos] || "");
  } else if (/^[ -~]+$/.test(data) && line.length + data.length <= 255) {
    line += data;
    term.write(data);
  }
});
ready();
