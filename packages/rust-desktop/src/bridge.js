(() => {
  if (window.__RUST_CODE_INIT__) return;
  window.__RUST_CODE_INIT__ = true;

  const cfg = __RUST_BOOTSTRAP_CONFIG__;

  const b64ToU8 = (b64) => {
    const bin = atob(b64);
    const u8 = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
    return u8;
  };

  const u8ToB64 = (u8) => {
    let bin = "";
    const chunk = 0x8000;
    for (let i = 0; i < u8.length; i += chunk) {
      bin += String.fromCharCode.apply(null, u8.subarray(i, i + chunk));
    }
    return btoa(bin);
  };

  const encodeVal = (v) => {
    if (v instanceof Uint8Array) return { __rust_b64: u8ToB64(v) };
    if (v instanceof ArrayBuffer) return { __rust_b64: u8ToB64(new Uint8Array(v)) };
    if (Array.isArray(v)) return v.map(encodeVal);
    if (v && typeof v === "object") {
      const out = {};
      for (const k of Object.keys(v)) {
        if (v[k] !== undefined) out[k] = encodeVal(v[k]);
      }
      return out;
    }
    return v;
  };

  const decodeVal = (v) => {
    if (Array.isArray(v)) return v.map(decodeVal);
    if (v && typeof v === "object") {
      if (typeof v.__rust_b64 === "string" && Object.keys(v).length === 1) {
        return b64ToU8(v.__rust_b64);
      }
      const out = {};
      for (const k of Object.keys(v)) out[k] = decodeVal(v[k]);
      return out;
    }
    return v;
  };

  window.electron = {
    windowID: cfg.windowID,
    bootstrap: cfg.bootstrap,
    storageSnapshot: Promise.resolve(cfg.storageSnapshot),
    plugins: Promise.resolve(cfg.plugins),
    getPathForFile: (file) => (file && typeof file.path === "string" ? file.path : ""),
  };

  const ch = new MessageChannel();
  let portSent = false;

  ch.port1.onmessage = (ev) => {
    try {
      window.ipc.postMessage(JSON.stringify({ kind: "rpc", message: encodeVal(ev.data) }));
    } catch (err) {
      console.error("[rust-code] ipc send failed", err);
    }
  };
  ch.port1.start();

  window.__rustIpcRecv = (msg) => {
    ch.port1.postMessage(decodeVal(msg));
  };

  window.__rustDragCancel = () => {
    window.dispatchEvent(new Event("opencode:drag-cancel"));
  };

  const deliverPort = () => {
    if (portSent) return;
    portSent = true;
    window.postMessage("desktop-rpc-port", "*", [ch.port2]);
  };

  window.addEventListener("rust-code:ipc-listening", deliverPort, { once: true });
  window.addEventListener("load", () => setTimeout(deliverPort, 0), { once: true });

  // Native Windows frameless drag region + caption controls in the reserved 138x44 top-right slot
  const setupChrome = () => {
    if (document.getElementById("rust-win-controls")) return;

    const style = document.createElement("style");
    style.textContent = `
      #rust-win-controls {
        position: fixed;
        top: 0;
        right: 0;
        width: 138px;
        height: 44px;
        display: flex;
        align-items: stretch;
        z-index: 99999;
        user-select: none;
        pointer-events: auto;
        color: var(--v2-icon-icon-base, var(--icon-strong-base, currentColor));
      }
      #rust-win-controls button {
        width: 46px;
        height: 44px;
        border: none;
        margin: 0;
        padding: 0;
        background: transparent;
        color: inherit;
        display: inline-flex;
        align-items: center;
        justify-content: center;
        cursor: default;
        outline: none;
        transition: background-color 100ms ease, color 100ms ease;
      }
      #rust-win-controls button:hover {
        background: var(--v2-overlay-simple-overlay-hover, rgba(128, 128, 128, 0.16));
      }
      #rust-win-controls button.rust-close:hover {
        background: #c42b1c;
        color: #ffffff;
      }
    `;
    document.head.appendChild(style);

    const bar = document.createElement("div");
    bar.id = "rust-win-controls";
    bar.innerHTML = `
      <button type="button" aria-label="Minimize" data-win-action="minimize">
        <svg width="10" height="10" viewBox="0 0 10 10"><path d="M1 5h8" stroke="currentColor" stroke-width="1"/></svg>
      </button>
      <button type="button" aria-label="Maximize" data-win-action="toggleMaximize">
        <svg width="10" height="10" viewBox="0 0 10 10" fill="none"><rect x="1.5" y="1.5" width="7" height="7" stroke="currentColor" stroke-width="1"/></svg>
      </button>
      <button type="button" class="rust-close" aria-label="Close" data-win-action="close">
        <svg width="10" height="10" viewBox="0 0 10 10"><path d="M1.5 1.5l7 7M8.5 1.5l-7 7" stroke="currentColor" stroke-width="1.1"/></svg>
      </button>
    `;
    bar.addEventListener("click", (e) => {
      const btn = e.target.closest("button[data-win-action]");
      if (!btn) return;
      window.ipc.postMessage(JSON.stringify({ kind: "win", action: btn.dataset.winAction }));
    });
    document.body.appendChild(bar);

    const interactiveSel =
      'button, a, input, textarea, select, [role="button"], [role="tab"], [role="menuitem"], [data-titlebar-tab], [data-titlebar-tab-item], [data-component="icon-button-v2"], #rust-win-controls';

    document.addEventListener("mousedown", (e) => {
      if (e.button !== 0) return;
      const target = e.target;
      if (!(target instanceof Element)) return;
      if (target.closest(interactiveSel)) return;
      if (target.closest('[data-tauri-drag-region], [data-component="startup-splash"], [data-component="first-launch-splash"]')) {
        window.ipc.postMessage(JSON.stringify({ kind: "win", action: "drag" }));
      }
    });

    document.addEventListener("dblclick", (e) => {
      if (e.button !== 0) return;
      const target = e.target;
      if (!(target instanceof Element)) return;
      if (target.closest(interactiveSel)) return;
      if (target.closest("[data-tauri-drag-region]")) {
        window.ipc.postMessage(JSON.stringify({ kind: "win", action: "toggleMaximize" }));
      }
    });
  };

  if (document.body) {
    setupChrome();
  } else {
    document.addEventListener("DOMContentLoaded", setupChrome, { once: true });
  }
})();
