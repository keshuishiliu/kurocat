/**
 * 鼠标点击点状图（Canvas 2D，无依赖）。
 *
 * 与轨迹播放器同一套坐标口径：直接取 events 表里的屏幕坐标，按本次点集
 * 的 bounds 自适应铺满画布。颜色只表示分类；设备的区分交给上面的设备筛选 chip。
 */

export interface ClickPoint {
  t: number;
  x: number;
  y: number;
  /** 0 左键 / 1 右键 / 2 中键 */
  button: number;
  cat?: string | null;
  src?: string | null;
}

/** 悬浮提示文案由调用方生成（要带上设备名 / 分类名 / 按键中文名）。 */
export interface ClickScatterOptions {
  colorFor: (cat: string | null | undefined) => string;
  describe: (p: ClickPoint) => string;
}

interface Painted {
  px: number;
  py: number;
  p: ClickPoint;
}

const PAD_L = 44;
const PAD_R = 16;
const PAD_T = 14;
const PAD_B = 26;
const CELL = 12;
const HIT_RADIUS = 9;

function readVar(name: string, fallback: string): string {
  const v = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  return v || fallback;
}

function palette(): { bg: string; grid: string; text: string; muted: string } {
  return {
    bg: readVar('--trail-bg', '#0f1117'),
    grid: readVar('--trail-grid', 'rgba(255,255,255,0.05)'),
    text: readVar('--text', '#e6e9ef'),
    muted: readVar('--muted', '#8b909c'),
  };
}

/** 点击点状图。数据变了调 setPoints，换肤调 refreshTheme。 */
export class ClickScatter {
  private readonly canvas: HTMLCanvasElement;
  private readonly ctx: CanvasRenderingContext2D;
  private readonly tip: HTMLDivElement;
  private readonly opts: ClickScatterOptions;
  private colors = palette();
  private points: ClickPoint[] = [];
  private painted: Painted[] = [];
  /** 屏幕坐标分桶，悬浮时只查鼠标周围的 3×3 格，不让 5 万点拖慢鼠标 */
  private cells = new Map<string, Painted[]>();
  private resizeObserver: ResizeObserver | null = null;

  constructor(canvas: HTMLCanvasElement, opts: ClickScatterOptions) {
    const ctx = canvas.getContext('2d');
    if (!ctx) throw new Error('canvas 2d 不可用');
    this.canvas = canvas;
    this.ctx = ctx;
    this.opts = opts;

    this.tip = document.createElement('div');
    this.tip.className = 'chart-tip';
    this.tip.style.opacity = '0';
    document.body.appendChild(this.tip);

    canvas.addEventListener('mousemove', (ev) => this.onMove(ev));
    canvas.addEventListener('mouseleave', () => {
      this.tip.style.opacity = '0';
    });

    if (typeof ResizeObserver !== 'undefined') {
      this.resizeObserver = new ResizeObserver(() => this.draw());
      this.resizeObserver.observe(canvas);
    } else {
      window.addEventListener('resize', () => this.draw());
    }
    this.draw();
  }

  setPoints(points: ClickPoint[]): void {
    this.points = points.filter(
      (p) => Number.isFinite(p.t) && Number.isFinite(p.x) && Number.isFinite(p.y),
    );
    this.draw();
  }

  refreshTheme(): void {
    this.colors = palette();
    this.draw();
  }

  destroy(): void {
    this.resizeObserver?.disconnect();
    this.resizeObserver = null;
    this.tip.remove();
  }

  private onMove(ev: MouseEvent): void {
    const rect = this.canvas.getBoundingClientRect();
    const mx = ev.clientX - rect.left;
    const my = ev.clientY - rect.top;
    const cx = Math.floor(mx / CELL);
    const cy = Math.floor(my / CELL);
    let best: Painted | null = null;
    let bestD2 = HIT_RADIUS * HIT_RADIUS;
    for (let gx = cx - 1; gx <= cx + 1; gx++) {
      for (let gy = cy - 1; gy <= cy + 1; gy++) {
        for (const q of this.cells.get(`${gx},${gy}`) ?? []) {
          const d2 = (q.px - mx) ** 2 + (q.py - my) ** 2;
          if (d2 < bestD2) {
            bestD2 = d2;
            best = q;
          }
        }
      }
    }
    if (!best) {
      this.tip.style.opacity = '0';
      return;
    }
    this.tip.textContent = this.opts.describe(best.p);
    this.tip.style.opacity = '1';
    this.tip.style.left = `${Math.max(8, Math.min(ev.clientX + 14, window.innerWidth - this.tip.offsetWidth - 8))}px`;
    this.tip.style.top = `${Math.max(8, Math.min(ev.clientY + 16, window.innerHeight - this.tip.offsetHeight - 8))}px`;
  }

  private draw(): void {
    const cssW = this.canvas.clientWidth;
    const cssH = this.canvas.clientHeight;
    if (cssW < 20 || cssH < 20) return;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const pxW = Math.round(cssW * dpr);
    const pxH = Math.round(cssH * dpr);
    if (this.canvas.width !== pxW || this.canvas.height !== pxH) {
      this.canvas.width = pxW;
      this.canvas.height = pxH;
    }
    const ctx = this.ctx;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, cssW, cssH);
    ctx.fillStyle = this.colors.bg;
    ctx.fillRect(0, 0, cssW, cssH);

    if (!this.points.length) {
      ctx.fillStyle = this.colors.muted;
      ctx.font = '12px system-ui, sans-serif';
      ctx.textAlign = 'center';
      ctx.textBaseline = 'middle';
      ctx.fillText('这个时间范围没有点击数据', cssW / 2, cssH / 2);
      this.painted = [];
      this.cells.clear();
      return;
    }

    let minX = Infinity;
    let maxX = -Infinity;
    let minY = Infinity;
    let maxY = -Infinity;
    for (const p of this.points) {
      if (p.x < minX) minX = p.x;
      if (p.x > maxX) maxX = p.x;
      if (p.y < minY) minY = p.y;
      if (p.y > maxY) maxY = p.y;
    }
    const padX = Math.max(24, (maxX - minX) * 0.04);
    const padY = Math.max(24, (maxY - minY) * 0.04);
    const loX = minX - padX;
    const hiX = maxX + padX;
    const loY = minY - padY;
    const hiY = maxY + padY;
    const innerW = Math.max(1, cssW - PAD_L - PAD_R);
    const innerH = Math.max(1, cssH - PAD_T - PAD_B);
    // 与 TrailPlayer.project 保持同一套等比缩放居中口径，避免点击分布相对真实屏幕比例变形
    const bw = Math.max(1, hiX - loX);
    const bh = Math.max(1, hiY - loY);
    const scale = Math.min(innerW / bw, innerH / bh);
    const usedW = bw * scale;
    const usedH = bh * scale;
    const ox = PAD_L + (innerW - usedW) / 2;
    const oy = PAD_T + (innerH - usedH) / 2;
    const toX = (x: number): number => ox + (x - loX) * scale;
    const toY = (y: number): number => oy + (y - loY) * scale;

    // 淡网格 + 屏幕坐标刻度（对应等比投影区域）
    ctx.strokeStyle = this.colors.grid;
    ctx.lineWidth = 1;
    ctx.fillStyle = this.colors.muted;
    ctx.font = '10px ui-monospace, monospace';
    ctx.textAlign = 'center';
    ctx.textBaseline = 'top';
    for (let i = 0; i <= 4; i++) {
      const x = ox + (usedW * i) / 4;
      const y = oy + (usedH * i) / 4;
      ctx.beginPath();
      ctx.moveTo(x, oy);
      ctx.lineTo(x, oy + usedH);
      ctx.moveTo(ox, y);
      ctx.lineTo(ox + usedW, y);
      ctx.stroke();
      ctx.fillText(String(Math.round(loX + (bw * i) / 4)), x, oy + usedH + 6);
    }
    ctx.textAlign = 'right';
    ctx.textBaseline = 'middle';
    for (let i = 0; i <= 4; i++) {
      const y = oy + (usedH * i) / 4;
      ctx.fillText(String(Math.round(loY + (bh * i) / 4)), ox - 6, y);
    }

    // 按颜色分组批量画，避免每个点都切一次 fillStyle
    const byColor = new Map<string, Painted[]>();
    this.painted = new Array(this.points.length);
    this.cells.clear();
    for (let i = 0; i < this.points.length; i++) {
      const p = this.points[i];
      const q: Painted = { px: toX(p.x), py: toY(p.y), p };
      this.painted[i] = q;
      const color = this.opts.colorFor(p.cat);
      let group = byColor.get(color);
      if (!group) {
        group = [];
        byColor.set(color, group);
      }
      group.push(q);
      const key = `${Math.floor(q.px / CELL)},${Math.floor(q.py / CELL)}`;
      let cell = this.cells.get(key);
      if (!cell) {
        cell = [];
        this.cells.set(key, cell);
      }
      cell.push(q);
    }
    const r = this.points.length > 20_000 ? 1.2 : this.points.length > 5_000 ? 1.7 : 2.4;
    ctx.globalAlpha = 0.82;
    for (const [color, group] of byColor) {
      ctx.fillStyle = color;
      ctx.beginPath();
      for (const q of group) {
        ctx.moveTo(q.px + r, q.py);
        ctx.arc(q.px, q.py, r, 0, Math.PI * 2);
      }
      ctx.fill();
    }
    ctx.globalAlpha = 1;
  }
}
