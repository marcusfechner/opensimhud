/* Sample now-playing card for the browser mockup; the desktop app supplies real media data. */
HUD.register("music", {
  title: "Music",
  group: "Awareness",
  w: 320,
  hz: 4,
  mount(root) {
    const cover = HUD.h("div.mu-cover", { "aria-hidden": "true" });
    const title = HUD.h("span.mu-title.trunc", { text: "Circuit Lights" });
    const artist = HUD.h("span.mu-artist.trunc", { text: "OpenSimHUD Radio · Instrumental" });
    const state = HUD.h("span.mu-state", { "data-state": "playing", "aria-label": "Playing" });
    const fill = HUD.h("i");
    const pos = HUD.h("span.num");
    const len = HUD.h("span.num");
    root.append(HUD.h("div.hud-panel.mu-panel", null,
      cover,
      HUD.h("div.mu-text", null,
        HUD.h("div.mu-line", null, title, state),
        artist,
        HUD.h("div.mu-prog", null, HUD.h("div.bar.mu-bar", null, fill), HUD.h("div.mu-times", null, pos, len)))));

    const duration = 204;
    const clock = (seconds) => Math.floor(seconds / 60) + ":" + String(Math.floor(seconds % 60)).padStart(2, "0");
    return {
      update(s) {
        const current = s.t % duration;
        HUD.text(pos, clock(current));
        HUD.text(len, clock(duration));
        fill.style.transform = "scaleX(" + current / duration + ")";
      },
    };
  },
});
