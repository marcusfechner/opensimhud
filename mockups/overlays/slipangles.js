/* Four live tyre slip-angle traces, with the current value for each corner. */
HUD.register("slipangles", {
  title: "Tyre slip angles",
  group: "Core",
  w: 420,
  h: 128,
  hz: 60,
  options: [
    { key: "seconds", label: "Trace length", type: "range", min: 2, max: 20, step: 1, default: 6, unit: " s" },
    { key: "rangeDeg", label: "Scale", type: "range", min: 2, max: 30, step: 1, default: 12, unit: "°" },
    { key: "mode", label: "Display", type: "choice", default: "magnitude", choices: [["magnitude", "Magnitude"], ["signed", "Signed"]] },
    { key: "fl", label: "Front left", type: "color", default: "#3ddc84" },
    { key: "fr", label: "Front right", type: "color", default: "#22d3ee" },
    { key: "rl", label: "Rear left", type: "color", default: "#f6c445" },
    { key: "rr", label: "Rear right", type: "color", default: "#b46bff" },
  ],
  mount(root, _state, opts) {
    const names = ["FL", "FR", "RL", "RR"];
    const colors = [opts.options.fl, opts.options.fr, opts.options.rl, opts.options.rr];
    const mode = opts.options.mode;
    const range = Number(opts.options.rangeDeg) || 12;
    const seconds = Number(opts.options.seconds) || 6;
    const panel = HUD.h("div.hud-panel.sliptrace-panel");
    const values = HUD.h("div.sliptrace-values");
    const readouts = names.map((name, i) => {
      const value = HUD.h("span.sliptrace-value", { text: name + " —", style: { color: colors[i] } });
      values.append(value);
      return value;
    });
    const modeLabel = HUD.h("span.sliptrace-mode", { text: mode === "signed" ? "SIGNED" : "MAGNITUDE" });
    const header = HUD.h("div.sliptrace-header", null, values, modeLabel);
    const canvas = HUD.h("canvas.sliptrace-canvas", { role: "img", "aria-label": "Four tyre slip-angle traces" });
    panel.append(header, canvas);
    root.append(panel);

    const W = 398, H = 93, left = 38, right = W - 8, top = 15, bottom = H - 10;
    const ctx = HUD.canvas(canvas, W, H);
    const samples = [];
    const colorsCss = colors.map(String);
    const clamp = (v) => Math.max(-range, Math.min(range, v));
    const yFor = (v) => mode === "signed"
      ? top + (range - clamp(v)) / (2 * range) * (bottom - top)
      : bottom - Math.min(range, Math.abs(v)) / range * (bottom - top);

    function draw() {
      ctx.clearRect(0, 0, W, H);
      ctx.font = "10px " + HUD.css("--font-ui");
      ctx.textAlign = "right";
      ctx.textBaseline = "middle";
      ctx.lineWidth = 1;
      const levels = mode === "signed" ? [range, 0, -range] : [range, range / 2, 0];
      for (let i = 0; i < levels.length; i++) {
        const value = levels[i];
        const y = yFor(value);
        const strong = mode === "signed" ? i === 1 : i === 2;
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
      for (let channel = 0; channel < 4; channel++) {
        ctx.strokeStyle = colorsCss[channel];
        ctx.lineWidth = 1.7;
        ctx.lineJoin = "round";
        ctx.lineCap = "round";
        ctx.beginPath();
        let drawing = false;
        for (const sample of samples) {
          const x = right - ((latest - sample.t) / seconds) * (right - left);
          if (x < left) continue;
          const y = yFor(sample.values[channel]);
          if (drawing) ctx.lineTo(x, y);
          else ctx.moveTo(x, y);
          drawing = true;
        }
        ctx.stroke();
      }
    }

    return {
      update(s) {
        const angles = s.player.slipAnglesDeg;
        if (!angles || angles.length < 4) return;
        const copy = Array.from(angles, Number);
        samples.push({ t: s.t, values: copy });
        while (samples.length > 360 || (samples.length > 1 && s.t - samples[0].t > seconds + 1)) samples.shift();
        for (let i = 0; i < names.length; i++) {
          const shown = mode === "magnitude" ? Math.abs(copy[i]) : copy[i];
          const signed = mode === "signed" && shown > 0 ? "+" : "";
          HUD.text(readouts[i], names[i] + " " + signed + shown.toFixed(1) + "°");
        }
        draw();
      },
      theme: draw,
    };
  },
});
