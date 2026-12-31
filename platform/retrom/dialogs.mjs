// SPDX-License-Identifier: MPL-2.0
// In-canvas scoped FileDialog picker shared across Retrom CrySirror web cores.
// Always mounted inside `canvas.parentElement` (never document.body) so it
// never blocks Retrom's top-bar Exit/Pause controls and never calls native
// window.alert / window.confirm / window.prompt.

export function createDialogHost(canvas, onResolve) {
  const container = canvas?.parentElement ?? null;
  let activeOverlay = null;
  let activeId = null;

  const dismiss = (result) => {
    const id = activeId;
    activeId = null;
    if (activeOverlay) {
      activeOverlay.remove();
      activeOverlay = null;
    }
    if (id !== null) {
      onResolve(id, result);
    }
  };

  const open = (id, request, existingSaveFiles = []) => {
    if (activeId !== null) {
      dismiss(null);
    }
    if (!container || !container.ownerDocument) {
      onResolve(id, null);
      return;
    }
    activeId = id;
    const doc = container.ownerDocument;
    const computed = container.ownerDocument.defaultView?.getComputedStyle?.(container);
    if (computed && computed.position === "static") {
      container.style.position = "relative";
    }

    const overlay = doc.createElement("div");
    overlay.dataset.retromDialog = "true";
    Object.assign(overlay.style, {
      position: "absolute",
      inset: "0",
      zIndex: "20",
      display: "flex",
      alignItems: "center",
      justifyContent: "center",
      background: "rgba(10, 12, 18, 0.72)",
      color: "#f4f6fb",
      fontFamily: "system-ui, -apple-system, sans-serif",
      fontSize: "14px",
      padding: "16px",
      boxSizing: "border-box",
    });

    const card = doc.createElement("div");
    Object.assign(card.style, {
      width: "min(420px, 100%)",
      maxHeight: "90%",
      display: "flex",
      flexDirection: "column",
      gap: "12px",
      background: "#1c202b",
      border: "1px solid rgba(255, 255, 255, 0.14)",
      borderRadius: "8px",
      padding: "16px",
      boxShadow: "0 12px 32px rgba(0, 0, 0, 0.45)",
      boxSizing: "border-box",
    });

    const titleEl = doc.createElement("div");
    titleEl.textContent = request.title || (request.kind === "save" ? "Save File" : "Open File");
    Object.assign(titleEl.style, { fontWeight: "600", fontSize: "15px" });
    card.appendChild(titleEl);

    const input = doc.createElement("input");
    input.type = "text";
    input.value = request.default_name || request.initial || "";
    input.placeholder = request.kind === "folder" ? "SaveData" : "filename.dat";
    Object.assign(input.style, {
      width: "100%",
      padding: "8px 10px",
      borderRadius: "6px",
      border: "1px solid rgba(255, 255, 255, 0.22)",
      background: "#11141c",
      color: "#f4f6fb",
      boxSizing: "border-box",
    });
    card.appendChild(input);

    if (Array.isArray(existingSaveFiles) && existingSaveFiles.length > 0) {
      const list = doc.createElement("div");
      Object.assign(list.style, {
        maxHeight: "140px",
        overflowY: "auto",
        border: "1px solid rgba(255, 255, 255, 0.12)",
        borderRadius: "6px",
        background: "#141821",
      });
      for (const file of existingSaveFiles) {
        const item = doc.createElement("button");
        item.type = "button";
        item.textContent = file;
        Object.assign(item.style, {
          display: "block",
          width: "100%",
          textAlign: "left",
          padding: "6px 10px",
          background: "transparent",
          border: "none",
          color: "#dbe2f0",
          cursor: "pointer",
        });
        item.addEventListener("click", () => {
          input.value = file;
        });
        list.appendChild(item);
      }
      card.appendChild(list);
    }

    const actions = doc.createElement("div");
    Object.assign(actions.style, {
      display: "flex",
      justifyContent: "flex-end",
      gap: "8px",
    });

    const cancelBtn = doc.createElement("button");
    cancelBtn.type = "button";
    cancelBtn.textContent = "Cancel";
    Object.assign(cancelBtn.style, {
      padding: "6px 14px",
      borderRadius: "6px",
      border: "1px solid rgba(255, 255, 255, 0.2)",
      background: "transparent",
      color: "#f4f6fb",
      cursor: "pointer",
    });
    cancelBtn.addEventListener("click", () => dismiss(null));

    const okBtn = doc.createElement("button");
    okBtn.type = "button";
    okBtn.textContent = request.kind === "save" ? "Save" : "Open";
    Object.assign(okBtn.style, {
      padding: "6px 14px",
      borderRadius: "6px",
      border: "none",
      background: "#3b82f6",
      color: "#ffffff",
      cursor: "pointer",
      fontWeight: "600",
    });
    const confirmSelection = () => {
      const val = input.value.trim();
      if (!val && request.kind !== "folder") {
        dismiss(null);
      } else {
        dismiss(val);
      }
    };
    okBtn.addEventListener("click", confirmSelection);

    actions.appendChild(cancelBtn);
    actions.appendChild(okBtn);
    card.appendChild(actions);

    overlay.addEventListener("keydown", (event) => {
      event.stopPropagation();
      if (event.key === "Escape") {
        event.preventDefault();
        dismiss(null);
      } else if (event.key === "Enter") {
        event.preventDefault();
        confirmSelection();
      }
    });

    overlay.appendChild(card);
    container.appendChild(overlay);
    activeOverlay = overlay;
    input.focus({ preventScroll: true });
    input.select();
  };

  return {
    open,
    isOpen: () => activeOverlay !== null,
    dispose: () => dismiss(null),
  };
}
