(function () {
  var root = document.documentElement;
  var options = {
    theme: ["catppuccin", "navy", "neutral"],
    mode: ["system", "light", "dark"],
    flavor: ["mocha", "macchiato", "frappe"],
    font: ["sans", "serif", "mono"],
    size: ["s", "m", "l"],
    width: ["narrow", "normal", "wide"]
  };
  var defaults = { theme: "catppuccin", mode: "system", flavor: "mocha", font: "sans", size: "m", width: "normal" };
  var dark = matchMedia("(prefers-color-scheme: dark)");

  function read() {
    var saved = {};
    try {
      saved = JSON.parse(localStorage.getItem("brain.prefs") || "{}") || {};
      var old = localStorage.getItem("brain.theme");
      if (!saved.mode && (old === "light" || old === "dark")) {
        saved.mode = old;
      }
    } catch (e) {
      saved = {};
    }
    var prefs = {};
    for (var key in defaults) {
      prefs[key] = options[key].indexOf(saved[key]) < 0 ? defaults[key] : saved[key];
    }
    return prefs;
  }

  function apply(prefs) {
    var night = prefs.mode === "system" ? dark.matches : prefs.mode === "dark";
    root.dataset.scheme = night ? "dark" : "light";
    root.dataset.theme = prefs.theme;
    if (prefs.theme === "catppuccin") {
      root.dataset.flavor = prefs.flavor;
    } else {
      delete root.dataset.flavor;
    }
    root.dataset.font = prefs.font;
    root.dataset.size = prefs.size;
    root.dataset.width = prefs.width;
  }

  window.brainPrefs = { read: read, apply: apply };
  apply(read());
  dark.addEventListener("change", function () {
    apply(read());
  });
})();
