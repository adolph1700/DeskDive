(function () {
  "use strict";

  // 4-tab install box switcher
  document.querySelectorAll("[data-install-tabs]").forEach(function (root) {
    var tabs = Array.prototype.slice.call(root.querySelectorAll('[role="tab"]'));
    var panels = Array.prototype.slice.call(root.querySelectorAll('[role="tabpanel"]'));

    function activate(targetId) {
      tabs.forEach(function (tab) {
        var active = tab.getAttribute("aria-controls") === targetId;
        tab.setAttribute("aria-selected", active ? "true" : "false");
        tab.setAttribute("tabindex", active ? "0" : "-1");
      });
      panels.forEach(function (panel) {
        if (panel.id === targetId) {
          panel.removeAttribute("hidden");
        } else {
          panel.setAttribute("hidden", "");
        }
      });
    }

    tabs.forEach(function (tab, index) {
      tab.addEventListener("click", function () {
        activate(tab.getAttribute("aria-controls"));
      });
      tab.addEventListener("keydown", function (ev) {
        var next = null;
        if (ev.key === "ArrowRight") next = tabs[(index + 1) % tabs.length];
        if (ev.key === "ArrowLeft") next = tabs[(index - 1 + tabs.length) % tabs.length];
        if (next) {
          ev.preventDefault();
          next.focus();
          activate(next.getAttribute("aria-controls"));
        }
      });
    });
  });

  // Accessible copy buttons
  document.querySelectorAll("[data-copy-target]").forEach(function (btn) {
    var defaultLabel = btn.textContent;
    btn.addEventListener("click", function () {
      var target = document.getElementById(btn.getAttribute("data-copy-target"));
      if (!target) return;
      var text = target.textContent.trim();
      var done = function () {
        btn.textContent = btn.getAttribute("data-copied-label") || "Copied";
        btn.setAttribute("data-copied", "true");
        window.setTimeout(function () {
          btn.textContent = defaultLabel;
          btn.removeAttribute("data-copied");
        }, 1800);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done).catch(function () {});
      }
    });
  });

  // Reserved 16:9 launch video stage preview toggle (HUD wireframe <-> live X11 GIF)
  var toggleBtn = document.getElementById("stage-preview-toggle");
  var hudView = document.getElementById("stage-hud-view");
  var gifView = document.getElementById("stage-gif-view");
  if (toggleBtn && hudView && gifView) {
    toggleBtn.addEventListener("click", function () {
      var showingGif = !gifView.hasAttribute("hidden");
      if (showingGif) {
        gifView.setAttribute("hidden", "");
        hudView.removeAttribute("hidden");
        toggleBtn.textContent = toggleBtn.getAttribute("data-gif-label") || "Show X11 capture GIF";
      } else {
        hudView.setAttribute("hidden", "");
        gifView.removeAttribute("hidden");
        toggleBtn.textContent = toggleBtn.getAttribute("data-hud-label") || "Show HUD frame";
      }
    });
  }
})();
