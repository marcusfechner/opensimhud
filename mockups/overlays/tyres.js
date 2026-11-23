/* Four-corner tyre state, showing core and surface temperature together. */
HUD.register("tyres", {
  title: "Tyres",
  group: "Car & strategy",
  w: 270,
  hz: 4,
  mount(root) {
    const P_LO = 26, P_HI = 27, B_LO = 300, B_HI = 650;
    const STOPS = [60, 75, 86, 97, 108];
    const RAMP = ["--t-cold", "--t-cool", "--t-ok", "--t-warm", "--t-hot"];
    let ramp = [];
    const comp = HUD.h("span.badge.comp");
    const stint = HUD.h("span.num.dim");
    const head = HUD.h("div.hud-head", null, HUD.h("span.title", { text: "Tyres" }), comp, HUD.h("span.spacer"), stint);
    const grid = HUD.h("div.ty-grid");
    const corners = [];

    ["FL", "FR", "RL", "RR"].forEach((name, k) => {
      const left = k % 2 === 0;
      const coreBlock = HUD.h("div.ty-core");
      const surface = HUD.h("div.ty-surface");
      const block = HUD.h("div.ty-block", null, coreBlock, surface);
      if (k >= 2) block.classList.add("rear");
      const wearFill = HUD.h("i");
      const wear = HUD.h("div.bar.ty-wear", null, wearFill);
      const brakeDisc = HUD.h("i.ty-disc");
      const tyre = HUD.h("div.ty-tyre", null, block, brakeDisc, wear);
      const pressure = HUD.h("span.ty-press.num");
      const core = HUD.h("span.num");
      const wearText = HUD.h("span.num");
      const brake = HUD.h("span.num");
      const info = HUD.h("div.ty-info", null,
        HUD.h("div.ty-press-row", null, pressure, HUD.h("small", { text: "psi" })),
        HUD.h("div.ty-kv", null, HUD.h("span.dim", { text: "Core" }), HUD.h("span", null, core, HUD.h("small", { text: "°" }))),
        HUD.h("div.ty-kv.ty-wear-row", null, HUD.h("span.dim", { text: "Wear" }), wearText),
        HUD.h("div.ty-kv", null, HUD.h("span.dim", { text: "Brake" }), HUD.h("span", null, brake, HUD.h("small", { text: "°" }))));
      const cell = HUD.h("div.ty-corner", null, ...(left ? [tyre, info] : [info, tyre]));
      cell.classList.add(left ? "left" : "right");
      cell.append(HUD.h("span.ty-name", { text: name }));
      grid.append(cell);
      corners.push({ block, coreBlock, surface, wearFill, pressure, core, wearText, brake, brakeDisc });
    });

    const panel = HUD.h("div.hud-panel", null, head, HUD.h("div.hud-body", null, grid));
    root.append(panel);

    function readRamp() {
      ramp = RAMP.map((name) => {
        const hex = HUD.css(name).replace("#", "");
        const n = parseInt(hex.length === 3 ? hex.replace(/./g, "$&$&") : hex, 16);
        return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
      });
    }
    const rgb = (c) => "rgb(" + c[0] + "," + c[1] + "," + c[2] + ")";
    function tempColor(value) {
      if (value <= STOPS[0]) return rgb(ramp[0]);
      for (let i = 1; i < STOPS.length; i++) {
        if (value <= STOPS[i]) {
          const f = (value - STOPS[i - 1]) / (STOPS[i] - STOPS[i - 1]);
          const a = ramp[i - 1], b = ramp[i];
          return rgb(a.map((channel, k) => Math.round(channel + (b[k] - channel) * f)));
        }
      }
      return rgb(ramp[ramp.length - 1]);
    }
    const backgrounds = new WeakMap();
    const bg = (el, value) => {
      if (backgrounds.get(el) !== value) {
        backgrounds.set(el, value);
        el.style.background = value;
      }
    };
    const band = (value, low, high) => value < low ? "low" : value > high ? "high" : "ok";
    readRamp();

    return {
      update(s) {
        const p = s.player;
        HUD.text(comp, p.tyres[0].compound === "DHE" ? "Dry" : p.tyres[0].compound);
        HUD.text(stint, "Stint " + p.stintLaps + (p.stintLaps === 1 ? " lap" : " laps"));
        for (let k = 0; k < 4; k++) {
          const tyre = p.tyres[k], c = corners[k];
          const outer = tempColor(tyre.o), middle = tempColor(tyre.m), inner = tempColor(tyre.i);
          const first = k % 2 === 0 ? outer : inner;
          const last = k % 2 === 0 ? inner : outer;
          HUD.cls(c.block, "has-surface", true);
          bg(c.coreBlock, tempColor(tyre.core));
          bg(c.surface, "linear-gradient(to right, " + first + " 0%, " + middle + " 50%, " + last + " 100%)");
          c.wearFill.style.transform = "scaleX(" + tyre.wear.toFixed(3) + ")";
          HUD.data(c.wearFill, "w", tyre.wear < 0.7 ? "low" : "ok");
          HUD.text(c.pressure, tyre.pressure.toFixed(1));
          HUD.data(c.pressure, "band", band(tyre.pressure, P_LO, P_HI));
          HUD.text(c.core, Math.round(tyre.core).toString());
          HUD.text(c.wearText, Math.round(tyre.wear * 100) + "%");
          HUD.text(c.brake, Math.round(tyre.brake).toString());
          HUD.data(c.brakeDisc, "band", band(tyre.brake, B_LO, B_HI));
        }
      },
      theme() {
        readRamp();
        for (const c of corners) { backgrounds.delete(c.coreBlock); backgrounds.delete(c.surface); }
      },
    };
  },
});
