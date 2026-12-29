/* Track map: circuit outline (cached), cars as class-colored dots, player emphasized.
   The outline can be unknown at first (ACC and EVO learn it from a lap): then a calm note
   shows, and everything is rebuilt as soon as a new track object arrives. */
import "./trackmap.css";
import { HUD } from "../hud";
import { framelessOption } from "./map-options";
import type { ViewCar, ViewState, ViewTrack } from "../view";

interface Geometry {
  n: number;
  scale: number;
  offsetX: number;
  offsetY: number;
  closed: boolean;
  /** Car `pct` is timing progress, not outline position: place cars by world position. */
  world: boolean;
  sx: Float32Array;
  sy: Float32Array;
  heading: Float32Array;
  sec: number[];
  full: Path2D;
  sectorPaths: Path2D[];
  pit: Path2D;
}

HUD.register("trackmap", {
  title: "Track map",
  group: "awareness",
  w: 300,
  h: 210,
  hz: 20,
  resize: "both",
  minW: 200,
  minH: 150,
  options: [framelessOption],
  mount(root, state, opts) {
    const { h } = HUD;
    const W = opts.w, H = opts.h ?? 210, PAD = 20;

    const canvas = h("canvas") as HTMLCanvasElement;
    const name = h("span.tm-name");
    const len = h("span.tm-len.num");
    const label = h("div.tm-label", null, name, len);
    const empty = h("div.tm-empty", { text: "Track map appears after one lap" });
    const panel = h("div.hud-panel.tm-panel", null, canvas, label, empty);
    const frameless = opts.options.frameless === "on";
    HUD.cls(panel, "map-frameless", frameless);
    root.append(panel);

    const ctx = HUD.canvas(canvas, W, H);
    const off = document.createElement("canvas");

    /* fit the track into the box (leave room for the label at the top) */
    function build(track: ViewTrack): Geometry | null {
      const n = track.n;
      if (n < 3) return null;
      let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
      for (let i = 0; i < n; i++) {
        const x = track.x[i], y = track.y[i];
        if (x < minX) minX = x; if (x > maxX) maxX = x;
        if (y < minY) minY = y; if (y > maxY) maxY = y;
      }
      const top = PAD + 12;
      const sc = Math.min((W - PAD * 2) / (maxX - minX || 1), (H - top - PAD) / (maxY - minY || 1));
      const ox = (W - (maxX - minX) * sc) / 2 - minX * sc;
      const oy = top + (H - top - PAD - (maxY - minY) * sc) / 2 - minY * sc;
      const sx = new Float32Array(n), sy = new Float32Array(n);
      for (let i = 0; i < n; i++) { sx[i] = track.x[i] * sc + ox; sy[i] = track.y[i] * sc + oy; }

      const pathRange = (a: number, b: number, whole = false) => {
        if (!track.closed) {
          const p = new Path2D();
          const i0 = Math.min(n - 1, Math.floor(a * (n - 1)));
          const i1 = Math.min(n - 1, Math.ceil(b * (n - 1)));
          p.moveTo(sx[i0], sy[i0]);
          for (let i = i0 + 1; i <= i1; i++) p.lineTo(sx[i], sy[i]);
          return p;
        }
        // Work on an unwrapped forward arc; interpolate both endpoints.
        const p = new Path2D();
        const end = whole ? a + 1 : b < a ? b + 1 : b;
        const point = (fraction: number) => {
          const f = fraction * n, base = Math.floor(f), t = f - base;
          const i = ((base % n) + n) % n, j = (i + 1) % n;
          return [sx[i] + (sx[j] - sx[i]) * t, sy[i] + (sy[j] - sy[i]) * t] as const;
        };
        const start = point(a);
        p.moveTo(start[0], start[1]);
        for (let i = Math.floor(a * n) + 1; i < end * n; i++) p.lineTo(sx[i % n], sy[i % n]);
        const finish = point(end);
        p.lineTo(finish[0], finish[1]);
        return p;
      };
      const full = pathRange(0, 1, track.closed);
      if (track.closed) full.closePath();
      const sec = track.geometrySectorStarts ?? track.sectors;
      const sectorPaths = sec.map((s, k) => pathRange(s, k + 1 < sec.length ? sec[k + 1] : track.closed ? sec[0] : 1, track.closed && sec.length === 1));

      // pit lane: offset to the inside of the main straight (positive normal = right of travel)
      const pit = new Path2D();
      const from = 0.955, to = 1.045, steps = 60, offPx = 7;
      for (let k = 0; track.closed && k <= steps; k++) {
        const pct = (from + ((to - from) * k) / steps) % 1;
        const i = Math.floor(pct * n);
        const hd = track.heading[i];
        const x = sx[i] - Math.sin(hd) * offPx, y = sy[i] + Math.cos(hd) * offPx;
        if (k) pit.lineTo(x, y); else pit.moveTo(x, y);
      }
      return { n, scale: sc, offsetX: ox, offsetY: oy, closed: track.closed, world: track.timingProgress, sx, sy, heading: track.heading, sec, full, sectorPaths, pit };
    }

    function normalAt(g: Geometry, pct: number) {
      const f = g.closed ? pct * g.n : Math.max(0, Math.min(1, pct)) * (g.n - 1);
      const base = Math.floor(f), i = g.closed ? base % g.n : Math.min(g.n - 1, base);
      const j = g.closed ? (i + 1) % g.n : Math.min(i + 1, g.n - 1), t = f - base;
      const hd = g.heading[i];
      return { x: g.sx[i] + (g.sx[j] - g.sx[i]) * t, y: g.sy[i] + (g.sy[j] - g.sy[i]) * t, nx: -Math.sin(hd), ny: Math.cos(hd) };
    }

    let col: Record<string, string> = {};
    function readColors() {
      col = {
        text: HUD.css("--text"),
        dim: HUD.css("--text-dim"),
        faint: HUD.css("--text-faint"),
        edge: HUD.css("--track-edge"),
        line: HUD.css("--track-line"),
        accent: HUD.css("--accent"),
        accent2: HUD.css("--accent-2"),
        accentText: HUD.css("--accent-text"),
        yellow: HUD.css("--flag-yellow"),
        panel: HUD.css("--panel-bg"),
        font: HUD.css("--font-num"),
      };
    }

    function drawStatic(g: Geometry | null) {
      const c = HUD.canvas(off, W, H);
      c.clearRect(0, 0, W, H);
      if (!g) return;
      c.lineJoin = c.lineCap = "round";

      // pit lane
      c.strokeStyle = col.line;
      c.lineWidth = 2;
      c.setLineDash([3, 3]);
      c.stroke(g.pit);
      c.setLineDash([]);

      // soft accent glow under a crisp edge line
      const grad = c.createLinearGradient(0, 0, W, H);
      grad.addColorStop(0, col.accent);
      grad.addColorStop(1, col.accent2);
      c.globalAlpha = 0.25; c.strokeStyle = grad; c.lineWidth = 10; c.stroke(g.full);
      c.globalAlpha = 1; c.strokeStyle = col.edge; c.lineWidth = 3; c.stroke(g.full);

      // sector boundary ticks
      c.strokeStyle = col.accent;
      c.lineWidth = 2;
      for (let k = 1; k < g.sec.length; k++) {
        const p = normalAt(g, g.sec[k]);
        c.beginPath();
        c.moveTo(p.x - p.nx * 7, p.y - p.ny * 7);
        c.lineTo(p.x + p.nx * 7, p.y + p.ny * 7);
        c.stroke();
      }
      if (frameless || (g.closed && g.sec.length === 0)) return;
      // start / finish: chequered bar
      const sf = normalAt(g, g.sec[0] ?? 0);
      for (let k = -4; k < 4; k++) {
        c.fillStyle = k % 2 ? "#fff" : "#111";
        c.beginPath();
        const x0 = sf.x + sf.nx * k * 1.8, y0 = sf.y + sf.ny * k * 1.8;
        c.arc(x0, y0, 1.3, 0, Math.PI * 2);
        c.fill();
      }
      c.strokeStyle = "#fff";
      c.lineWidth = 2;
      c.beginPath();
      c.moveTo(sf.x - sf.nx * 8, sf.y - sf.ny * 8);
      c.lineTo(sf.x + sf.nx * 8, sf.y + sf.ny * 8);
      c.stroke();

      if (!g.closed) {
        const finish = normalAt(g, 1);
        c.strokeStyle = col.accent;
        c.beginPath();
        c.moveTo(finish.x - finish.nx * 8, finish.y - finish.ny * 8);
        c.lineTo(finish.x + finish.nx * 8, finish.y + finish.ny * 8);
        c.stroke();
      }

      // sector numbers, placed outside the track
      c.font = "600 10px " + col.font;
      c.fillStyle = col.faint;
      c.textAlign = "center";
      c.textBaseline = "middle";
      for (let k = 0; k < g.sec.length; k++) {
        const start = g.sec[k];
        let end = k + 1 < g.sec.length ? g.sec[k + 1] : g.closed ? g.sec[0] : 1;
        if (g.closed && end <= start) end += 1;
        const mid = ((start + end) / 2) % 1;
        const p = normalAt(g, mid);
        c.fillText("S" + (k + 1), p.x - p.nx * 16, p.y - p.ny * 16);
      }
    }

    const clsColor = (cls: string) => HUD.classColor(cls);

    // interpolate along the screen-space polyline (lateral offset is too small to matter at this scale)
    let PX = 0, PY = 0;
    function posOf(g: Geometry, c: ViewCar) {
      if (g.world) {
        PX = c.x * g.scale + g.offsetX;
        PY = c.y * g.scale + g.offsetY;
        return;
      }
      const f = g.closed ? c.pct * g.n : Math.max(0, Math.min(1, c.pct)) * (g.n - 1);
      const i = g.closed ? Math.floor(f) % g.n : Math.floor(f);
      const j = g.closed ? (i + 1) % g.n : Math.min(i + 1, g.n - 1), t = f - Math.floor(f);
      PX = g.sx[i] + (g.sx[j] - g.sx[i]) * t;
      PY = g.sy[i] + (g.sy[j] - g.sy[i]) * t;
    }

    let track: ViewTrack | null = null;
    let geo: Geometry | null = null;
    function setTrack(t: ViewTrack) {
      track = t;
      geo = build(t);
      HUD.text(name, t.name);
      HUD.text(len, t.length > 1 ? (t.length / 1000).toFixed(2) + " km" : "");
      empty.hidden = !!geo;
      drawStatic(geo);
    }

    function render(s: ViewState) {
      if (s.track !== track) setTrack(s.track);
      ctx.clearRect(0, 0, W, H);
      const g = geo;
      if (!g) return;
      ctx.drawImage(off, 0, 0, W, H);

      const ses = s.session;
      const yellow = g.sectorPaths[ses.yellowSector - 1];
      if (ses.flag === "yellow" && yellow) {
        ctx.lineJoin = ctx.lineCap = "round";
        ctx.strokeStyle = col.yellow;
        ctx.globalAlpha = 0.85;
        ctx.lineWidth = 5;
        ctx.stroke(yellow);
        ctx.globalAlpha = 1;
      }

      const cars = s.cars;
      const r = 4;
      for (let k = 0; k < cars.length; k++) {
        const c = cars[k];
        if (c.isPlayer || !c.located) continue;
        posOf(g, c);
        ctx.globalAlpha = c.inPit ? 0.35 : 1;
        ctx.beginPath();
        ctx.arc(PX, PY, r, 0, Math.PI * 2);
        ctx.fillStyle = clsColor(c.cls);
        ctx.fill();
        ctx.lineWidth = 1.2;
        ctx.strokeStyle = "rgba(0,0,0,0.65)";
        ctx.stroke();
      }
      ctx.globalAlpha = 1;

      // player last so it sits on top
      const me = s.player.car;
      if (g.world && !me.located) return;
      posOf(g, me);
      const px = PX, py = PY;
      ctx.beginPath();
      ctx.arc(px, py, 9, 0, Math.PI * 2);
      ctx.fillStyle = col.accent;
      ctx.fill();
      ctx.lineWidth = 2;
      ctx.strokeStyle = "rgba(0,0,0,0.6)";
      ctx.stroke();
      ctx.beginPath();
      ctx.arc(px, py, 12.5, 0, Math.PI * 2);
      ctx.strokeStyle = col.accent;
      ctx.globalAlpha = 0.45;
      ctx.stroke();
      ctx.globalAlpha = 1;
      ctx.fillStyle = col.accentText;
      ctx.font = "700 9px " + col.font;
      ctx.textAlign = "center";
      ctx.textBaseline = "middle";
      if (me.number > 0) ctx.fillText("" + me.number, px, py + 0.5);
    }

    readColors();
    setTrack(state.track);
    let lastState: ViewState | null = null;

    return {
      update(s: ViewState) { lastState = s; render(s); },
      theme() {
        readColors();
        drawStatic(geo);
        if (lastState) render(lastState);
      },
    };
  },
});
