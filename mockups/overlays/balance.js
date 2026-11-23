/* Rear minus front average slip-angle magnitude, centered on neutral balance. */
HUD.register("balance", {
  title: "Handling balance",
  group: "Core",
  w: 420,
  h: 128,
  hz: 60,
  options: [
    { key: "seconds", label: "Trace length", type: "range", min: 2, max: 20, step: 1, default: 6, unit: " s" },
    { key: "rangeDeg", label: "Scale", type: "range", min: 2, max: 20, step: 1, default: 6, unit: "°" },
    { key: "smoothing", label: "Smoothing", type: "choice", default: "light", choices: [["off", "Off"], ["light", "Light"], ["smooth", "Smooth"]] },
    { key: "under", label: "Understeer", type: "color", default: "#4c9dff" },
    { key: "over", label: "Oversteer", type: "color", default: "#f6c445" },
  ],
  mount(root, _state, opts) {
    const range = Number(opts.options.rangeDeg) || 6;
    const seconds = Number(opts.options.seconds) || 6;
    const over = String(opts.options.over);
    const under = String(opts.options.under);
    const panel = HUD.h("div.hud-panel.balance-panel");
    panel.style.setProperty("--balance-over", over);
    panel.style.setProperty("--balance-under", under);
    const title = HUD.h("span.balance-title", { text: "HANDLING BALANCE" });
    const readout = HUD.h("span.balance-readout", { text: "NO DATA —", "data-state": "no-data" });
    const header = HUD.h("div.balance-header", null, title, readout);
    const canvas = HUD.h("canvas.balance-canvas", { role: "img", "aria-label": "Rear minus front average tyre slip-angle magnitude" });
    panel.append(header, canvas);
    root.append(panel);

    const W = 398, H = 93, left = 38, right = W - 8, top = 15, bottom = H - 10;
    const center = (top + bottom) / 2;
    const ctx = HUD.canvas(canvas, W, H);
    const samples = [];
    const yFor = (v) => center - Math.max(-range, Math.min(range, v)) / range * ((bottom - top) / 2);

    function draw() {
      ctx.clearRect(0, 0, W, H);
      ctx.font = "10px " + HUD.css("--font-ui");
      ctx.textAlign = "right";
      ctx.textBaseline = "middle";
      ctx.lineWidth = 1;
      for (const value of [range, 0, -range]) {
        const y = yFor(value);
        const strong = value === 0;
        ctx.strokeStyle = HUD.css(strong ? "--track-edge" : "--track-line");
        ctx.setLineDash(strong ? [] : [2, 4]);
        ctx.beginPath();
        ctx.moveTo(left, Math.round(y) + 0.5);
        ctx.lineTo(right, Math.round(y) + 0.5);
        ctx.stroke();
        ctx.fillStyle = HUD.css(strong ? "--text-dim" : "--text-faint");
        ctx.fillText((value > 0 ? "+" : "") + value.toFixed(0) + "°", left - 5, y);
      }
      ctx.setLineDash([]);
      const latest = samples[samples.length - 1]?.t ?? 0;
      for (let i = 1; i < samples.length; i++) {
        const a = samples[i - 1], b = samples[i];
        const x1 = right - ((latest - a.t) / seconds) * (right - left);
        const x2 = right - ((latest - b.t) / seconds) * (right - left);
        if (x2 < left) continue;
        const color = (a.v + b.v) / 2 >= 0 ? over : under;
        ctx.strokeStyle = color;
        ctx.lineWidth = 1.8;
        ctx.lineCap = "round";
        ctx.beginPath();
        ctx.moveTo(Math.max(left, x1), yFor(a.v));
        ctx.lineTo(x2, yFor(b.v));
        ctx.stroke();
      }
    }

    return {
      update(s) {
        const value = Number(s.player.slipBalanceDeg);
        if (!Number.isFinite(value)) {
          HUD.text(readout, "NO DATA —");
          HUD.data(readout, "state", "no-data");
          return;
        }
        samples.push({ t: s.t, v: value });
        while (samples.length > 360 || (samples.length > 1 && s.t - samples[0].t > seconds + 1)) samples.shift();
        const sign = value > 0 ? "+" : value < 0 ? "−" : "";
        const degree = sign + Math.abs(value).toFixed(1) + "°";
        const state = Math.abs(value) <= 0.3 ? "neutral" : value > 0 ? "over" : "under";
        HUD.text(readout, state === "neutral" ? "NEUTRAL " + degree : (state === "over" ? "OVER " : "UNDER ") + degree);
        HUD.data(readout, "state", state);
        draw();
      },
      theme: draw,
    };
  },
});
