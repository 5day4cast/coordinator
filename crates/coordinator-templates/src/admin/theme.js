// Admin-only preference, HTMX double-submit guard, and error banner;
// apply theme before paint without loading the public app bundle.
const key = "coordinator-admin-theme";
let preference = "dark";
try { preference = localStorage.getItem(key) || "dark"; } catch (_) {}
if (!["light", "dark"].includes(preference)) preference = "dark";
function apply() {
  document.documentElement.dataset.theme = preference;
  const select = document.getElementById("admin-theme");
  if (select) select.value = preference;
}
apply();

function showAdminBanner(message) {
  const banner = document.getElementById("admin-htmx-error");
  if (!banner) return;
  banner.replaceChildren();
  const text = document.createElement("span");
  text.textContent = message;
  const dismiss = document.createElement("button");
  dismiss.type = "button";
  dismiss.className = "admin-htmx-dismiss";
  dismiss.textContent = "Dismiss";
  dismiss.addEventListener("click", () => {
    banner.hidden = true;
    banner.replaceChildren();
  });
  banner.append(text, dismiss);
  banner.hidden = false;
}

function clearAdminBanner() {
  const banner = document.getElementById("admin-htmx-error");
  if (!banner) return;
  banner.hidden = true;
  banner.replaceChildren();
}

const inFlightButtons = new WeakMap();

document.addEventListener("DOMContentLoaded", () => {
  const select = document.getElementById("admin-theme");
  if (select) {
    const label = select.closest("label");
    if (label) label.hidden = false;
    select.value = preference;
    select.addEventListener("change", () => {
      preference = select.value;
      try { localStorage.setItem(key, preference); } catch (_) {}
      apply();
    });
  }
});

// Prevent double-submission on HTMX admin mutations and clear stale error banners.
document.addEventListener("htmx:before:request", (event) => {
  const ctx = event.detail && event.detail.ctx;
  const source = ctx && ctx.sourceElement;
  if (!source) return;
  clearAdminBanner();
  const buttons = [];
  if (source.tagName === "BUTTON") {
    buttons.push(source);
  } else if (source.tagName === "FORM") {
    buttons.push(...source.querySelectorAll('button[type="submit"], button:not([type])'));
  }
  const disabled = buttons.filter((button) => !button.disabled);
  disabled.forEach((button) => {
    button.disabled = true;
    button.setAttribute("aria-busy", "true");
  });
  if (disabled.length > 0 && ctx) {
    inFlightButtons.set(ctx, disabled);
  }
});

document.addEventListener("htmx:finally:request", (event) => {
  const ctx = event.detail && event.detail.ctx;
  const buttons = ctx && inFlightButtons.get(ctx);
  if (!buttons) return;
  inFlightButtons.delete(ctx);
  buttons.forEach((button) => {
    if (button.isConnected) {
      button.disabled = false;
      button.removeAttribute("aria-busy");
    }
  });
});

document.addEventListener("htmx:after:request", (event) => {
  const ctx = event.detail && event.detail.ctx;
  const status = ctx && ctx.response && ctx.response.status;
  if (!status || status < 400) return;
  if (status === 401 || status === 403) {
    showAdminBanner("Admin session expired or unauthorized (HTTP " + status + "). Reload and sign in again.");
    return;
  }
  const body = String((ctx && ctx.text) || "");
  if (!body.includes("notification") && !body.includes("notice")) {
    showAdminBanner("Request failed (HTTP " + status + "). Check connectivity or server logs and retry.");
  }
});

document.addEventListener("htmx:error", () => {
  showAdminBanner("Network error or timeout while contacting the admin server. Check connectivity and retry.");
});
