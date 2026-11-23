/* Local PC time with 12/24 hour and seconds display options. */
HUD.register("clock", {
  title: "Clock",
  group: "Awareness",
  w: 130,
  hz: 2,
  options: [
    { key: "format", label: "Format", type: "choice", default: "24", choices: [["24", "24 hour"], ["12", "12 hour"]] },
    { key: "seconds", label: "Seconds", type: "choice", default: "off", choices: [["off", "Hide"], ["on", "Show"]] },
  ],
  mount(root, _state, opts) {
    const h12 = opts.options.format === "12";
    const seconds = opts.options.seconds === "on";
    const time = HUD.h("span.ck-time.num");
    const ampm = HUD.h("span.ck-ampm");
    root.append(HUD.h("div.hud-panel.ck-panel", null, time, ampm));
    const pad = (n) => String(n).padStart(2, "0");
    return {
      update() {
        const d = new Date();
        const hour = d.getHours();
        const shown = h12 ? (hour % 12 || 12) : hour;
        HUD.text(time, (h12 ? String(shown) : pad(shown)) + ":" + pad(d.getMinutes()) + (seconds ? ":" + pad(d.getSeconds()) : ""));
        HUD.text(ampm, h12 ? (hour < 12 ? "AM" : "PM") : "");
      },
    };
  },
});
