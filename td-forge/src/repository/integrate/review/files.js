document.addEventListener("keydown", e => {
    const rel = e.key === "[" ? "prev" : e.key === "]" ? "next" : "";
    if (!rel || e.metaKey || (e.ctrlKey && !e.altKey) || e.target.closest?.("input,select,textarea")) return;
    document.querySelector(`a[rel=${rel}]`)?.click?.();
});
