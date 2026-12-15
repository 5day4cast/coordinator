// Filter, bulk selection, and lazy click-to-preview playback for /admin/watch-videos.
function wireWatchVideoForms(root) {
  for (const form of root.querySelectorAll("form[data-video-curation]")) {
    if (form.dataset.wired === "true") continue;
    form.dataset.wired = "true";

    const rows = () => [...form.querySelectorAll("tr[data-video-row]")];
    const updateCount = () => {
      const checked = form.querySelectorAll('input[type="checkbox"][name="items"]:checked').length;
      for (const node of form.querySelectorAll("[data-selected-count]")) {
        node.textContent = String(checked);
      }
    };

    const filterInput = form.querySelector("[data-video-filter]");
    if (filterInput) {
      filterInput.addEventListener("keydown", (event) => {
        if (event.key === "Enter") event.preventDefault();
      });
      filterInput.addEventListener("input", () => {
        const needle = filterInput.value.trim().toLowerCase();
        for (const row of rows()) {
          const haystack = row.dataset.search || "";
          row.hidden = needle.length > 0 && !haystack.includes(needle);
        }
      });
    }

    const setVisible = (checked) => {
      for (const row of rows()) {
        if (row.hidden) continue;
        const box = row.querySelector('input[type="checkbox"][name="items"]');
        if (box) box.checked = checked;
      }
      updateCount();
    };

    form.querySelector("[data-select-visible]")?.addEventListener("click", () => setVisible(true));
    form.querySelector("[data-clear-visible]")?.addEventListener("click", () => setVisible(false));
    form.querySelector("[data-select-defaults]")?.addEventListener("click", () => {
      for (const box of form.querySelectorAll('input[type="checkbox"][name="items"]')) {
        box.checked = box.dataset.default === "true";
      }
      updateCount();
    });

    form.addEventListener("change", (event) => {
      if (event.target.matches('input[type="checkbox"][name="items"]')) updateCount();
    });

    // Lazy-load preview videos only while their <details> is open.
    for (const details of form.querySelectorAll("details.video-preview")) {
      details.addEventListener("toggle", () => {
        const slot = details.querySelector(".video-preview-slot");
        if (!slot) return;
        if (details.open) {
          const src = details.dataset.videoSrc;
          if (!src) return;
          const video = document.createElement("video");
          video.className = "video-preview-player";
          video.controls = true;
          video.muted = true;
          video.loop = true;
          video.playsInline = true;
          video.preload = "metadata";
          video.src = src;
          slot.replaceChildren(video);
          video.play().catch(() => {});
        } else {
          for (const video of slot.querySelectorAll("video")) {
            video.pause();
            video.removeAttribute("src");
            video.load();
          }
          slot.replaceChildren();
        }
      });
    }
  }
}

document.addEventListener("DOMContentLoaded", () => wireWatchVideoForms(document));
document.addEventListener("htmx:after:process", () => wireWatchVideoForms(document));
document.addEventListener("htmx:afterSwap", () => wireWatchVideoForms(document));
