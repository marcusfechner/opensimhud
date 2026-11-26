/* Minimap: heading-up, zoomed local map around the player (~300 m). The full track path is
   built once in world metres (again whenever a new track arrives); each frame only the
   canvas transform changes. */
import "./minimap.css";
import { HUD } from "../hud";
import { framelessOption } from "./map-options";
import type { ViewState, ViewTrack } from "../view";

interface Paths {
  road: Path2D;
  startLine: Path2D | null;
  finishLine: Path2D | null;
  sectorLines: Path2D[];
}

HUD.register("minimap", {
  title: "Minimap",
  group: "awareness",
  w: 220,
  h: 220,
  hz: 30,
  options: [framelessOption],
  mount(root, state, opts) {
    const { h } = HUD;
    const W = 220, H = 220;
    const CX = W / 2, CY = H * 0.64;   // player sits in the lower third, more road ahead
    const SCALE = 0.46;                // px per metre → ~300 m visible ahead

    const canvas = h("canvas") as HTMLCanvasElement;
    const empty = h("div.mm-empty", { text: "Map appears after one lap" });
    const panel = h("div.hud-panel.mm-panel", null, canvas, empty);
    const frameless = opts.options.frameless === "on";
    HUD.cls(panel, "map-frameless", frameless);
    root.append(panel);
    const ctx = HUD.canvas(canvas, W, H);
    const dpr = Math.min(2, window.devicePixelRatio || 1);

    // world-space paths
    function build(track: ViewTrack): Paths | null {
      const n = track.n;
      if (n < 3) return null;
      const road = new Path2D();
      road.moveTo(track.x[0], track.y[0]);
      for (let i = 1; i < n; i++) road.lineTo(track.x[i], track.y[i]);
      if (track.closed) road.closePath();
      const crossLine = (pct: number, half: number) => {
        const f = track.closed ? pct * n : Math.max(0, Math.min(1, pct)) * (n - 1);
        const base = Math.floor(f), i = track.closed ? base % n : Math.min(n - 1, base);
        const j = track.closed ? (i + 1) % n : Math.min(i + 1, n - 1), t = f - base;
        const x = track.x[i] + (track.x[j] - track.x[i]) * t, y = track.y[i] + (track.y[j] - track.y[i]) * t;
        const hd = track.heading[i];
        const nx = -Math.sin(hd), ny = Math.cos(hd);
        const p = new Path2D();
        p.moveTo(x - nx * half, y - ny * half);
        p.lineTo(x + nx * half, y + ny * half);
        return p;
      };
      const sectors = track.geometrySectorStarts ?? track.sectors;
      return { road, startLine: track.closed && sectors.length === 0 ? null : crossLine(sectors[0] ?? 0, 8), finishLine: track.closed ? null : crossLine(1, 8), sectorLines: sectors.slice(1).map((pct) => crossLine(pct, 7)) };
    }

    let col: Record<string, string> = {};
    function readColors() {
      col = {
        text: HUD.css("--text"),
        faint: HUD.css("--text-faint"),
        edge: HUD.css("--track-edge"),
        line: HUD.css("--track-line"),
        accent: HUD.css("--accent"),
        accent2: HUD.css("--accent-2"),
        font: HUD.css("--font-num"),
      };
    }
    readColors();

    let track: ViewTrack | null = null;
    let paths: Paths | null = null;
    function setTrack(t: ViewTrack) {
      track = t;
      paths = build(t);
      empty.hidden = !!paths;
    }
    setTrack(state.track);

    function render(s: ViewState) {
      if (s.track !== track) setTrack(s.track);
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, W, H);
      if (!paths) return;
      const me = s.player.car;
      const rot = -Math.PI / 2 - me.heading;
      const cos = Math.cos(rot), sin = Math.sin(rot);

      // distance rings (screen space)
      if (!frameless) {
        ctx.strokeStyle = col.line;
        ctx.lineWidth = 1;
        ctx.setLineDash([2, 4]);
        for (const m of [100, 200]) {
          ctx.beginPath();
          ctx.arc(CX, CY, m * SCALE, 0, Math.PI * 2);
          ctx.stroke();
        }
        ctx.setLineDash([]);
        ctx.fillStyle = col.faint;
        ctx.font = "500 9px " + col.font;
        ctx.fillText("100 m", CX + 4, CY - 100 * SCALE - 3);
      }

      // world → screen: translate to player, rotate heading-up, scale
      ctx.save();
      ctx.translate(CX, CY);
      ctx.rotate(rot);
      ctx.scale(SCALE, SCALE);
      ctx.translate(-me.x, -me.y);
      ctx.lineJoin = ctx.lineCap = "round";
      ctx.globalAlpha = 0.22;
      ctx.strokeStyle = col.accent;
      ctx.lineWidth = 30;
      ctx.stroke(paths.road);
      ctx.globalAlpha = 1;
      ctx.strokeStyle = col.edge;
      ctx.lineWidth = 14;
      ctx.stroke(paths.road);
      ctx.strokeStyle = "rgba(10, 13, 19, 0.9)";
      ctx.lineWidth = 10;
      ctx.stroke(paths.road);
      ctx.strokeStyle = col.accent;
      ctx.lineWidth = 3;
      for (const p of paths.sectorLines) ctx.stroke(p);
      if (!frameless) {
        ctx.strokeStyle = col.text;
        ctx.lineWidth = 3;
        if (paths.startLine) ctx.stroke(paths.startLine);
        if (paths.finishLine) {
          ctx.strokeStyle = col.accent;
          ctx.stroke(paths.finishLine);
        }
      }
      ctx.restore();

      // cars in screen space (constant size regardless of zoom)
      const cars = s.cars;
      for (let i = 0; i < cars.length; i++) {
        const c = cars[i];
        if (c.isPlayer || !c.located) continue;
        const dx = c.x - me.x, dy = c.y - me.y;
        const x = CX + (dx * cos - dy * sin) * SCALE;
        const y = CY + (dx * sin + dy * cos) * SCALE;
        if (x < -6 || x > W + 6 || y < -6 || y > H + 6) continue;
        ctx.globalAlpha = c.inPit ? 0.35 : 1;
        ctx.fillStyle = HUD.classColor(c.cls);
        ctx.beginPath();
        ctx.arc(x, y, 4.5, 0, Math.PI * 2);
        ctx.fill();
        ctx.lineWidth = 1.5;
        ctx.strokeStyle = "rgba(10, 13, 19, 0.85)";
        ctx.stroke();
      }
      ctx.globalAlpha = 1;

      // player arrow, always pointing up
      ctx.beginPath();
      ctx.moveTo(CX, CY - 9);
      ctx.lineTo(CX + 6.5, CY + 7);
      ctx.lineTo(CX, CY + 3.5);
      ctx.lineTo(CX - 6.5, CY + 7);
      ctx.closePath();
      ctx.fillStyle = col.text;
      ctx.shadowColor = col.accent;
      ctx.shadowBlur = 10;
      ctx.fill();
      ctx.shadowBlur = 0;
      ctx.lineWidth = 1.5;
      ctx.strokeStyle = col.accent;
      ctx.stroke();
    }

    let last: ViewState | null = null;
    return {
      update(s: ViewState) { last = s; render(s); },
      theme() { readColors(); if (last) render(last); },
    };
  },
});
