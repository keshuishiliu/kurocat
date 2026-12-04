/**
 * 鼠标轨迹播放器（Canvas 2D，无依赖）。
 *
 * 设计取舍：
 * - 时间是「压缩后」的：相邻两点间隔超过 2 秒时，只按 2 秒推进。
 *   否则看一段 8 小时的历史，绝大部分时间都在等用户发呆。
 * - 只画三层：整段淡色路线（预览）、已播放路径（实色）、最近 160 段的高亮尾迹 + 光标。
 *   一次性画 2 万个点每帧会掉帧，分层画能让 60fps 稳住。
 * - 颜色全部来自 CSS 变量，换主题只需要 refreshTheme()。
 */

export interface TrailPoint {
  t: number;
  x: number;
  y: number;
  /**
   * 采样时前台应用所属的分类 id（v5.2.1 起才有，老数据为 null）。
   * null = 未归类 / 锁屏 / 隐私窗口期间采的点，回放时显示灰色。
   */
  cat?: string | null;
  /**
   * 采样点来源机器的 machine_id（同步导入的远端点才有；本机为 null/undefined）。
   * 相邻两点来源不同时必须断线——两台机器同时使用的时间轴是交错的，
   * 照连就是横穿屏幕的假轨迹。
   */
  src?: string | null;
}

export interface TrailTick {
  timeMs: number;
  progress: number;
  playing: boolean;
}

/** 空闲压缩上限：两点间隔最多按这么长的虚拟时间推进。 */
const MAX_GAP_MS = 2000;
/**
 * 断线阈值：真实间隔超过它就不连线。
 *
 * 采样是 10 Hz，正常两点间隔 100 毫秒左右。中间断了几十秒，说明用户停下来了，
 * 下一个点可能是屏幕另一头——照连就是一条横穿整个屏幕的假轨迹。宁可断开。
 */
const BREAK_MS = 3000;
const TAIL_SEGMENTS = 160;

/** 投影函数（draw 里算好传给各绘制步骤）。 */
interface Proj {
  x: (v: number) => number;
  y: (v: number) => number;
}

/** 单台设备的轨迹子序列：idx 是该设备各点在合并数组里的下标（按 t 升序）。 */
interface DeviceTrack {
  key: string;
  idx: number[];
  /** breaks[j] = 设备自己的第 j 点与第 j-1 点间隔超过 BREAK_MS（不连线） */
  breaks: boolean[];
}

interface Palette {
  bg: string;
  grid: string;
  route: string;
  accent: string;
  accentSoft: string;
  cursor: string;
  text: string;
}

function readVar(name: string, fallback: string): string {
  const v = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  return v || fallback;
}

function currentPalette(): Palette {
  return {
    bg: readVar('--trail-bg', '#101217'),
    grid: readVar('--trail-grid', 'rgba(255,255,255,0.06)'),
    route: readVar('--trail-route', 'rgba(126,166,255,0.16)'),
    accent: readVar('--accent', '#7ea6ff'),
    accentSoft: readVar('--accent-soft', 'rgba(126,166,255,0.14)'),
    cursor: readVar('--accent', '#7ea6ff'),
    text: readVar('--muted', '#8b909c'),
  };
}

export class TrailPlayer {
  private readonly canvas: HTMLCanvasElement;
  private readonly ctx: CanvasRenderingContext2D;
  private points: TrailPoint[] = [];
  /** 压缩后的时间轴，与 points 一一对应，vtimes[0] === 0 */
  private vtimes: number[] = [];
  /** breaks[i] = true 表示第 i 点与第 i-1 点之间不连线（中间空了太久） */
  private breaks: boolean[] = [];
  private total = 0;
  private cursorMs = 0;
  private speed = 8;
  private playing = false;
  private raf = 0;
  private lastFrame = 0;
  private palette: Palette = currentPalette();
  private bounds = { minX: 0, maxX: 1, minY: 0, maxY: 1 };
  private resizeObserver: ResizeObserver | null = null;
  /**
   * 分类 → 颜色。参数是采样点的 cat 字段（可能为 null/undefined）。
   * statsMain 注入；不注入时维持原来的单色 accent 行为。
   * 每次绘制时才调用，分类改名/换色立即生效，不需要重载数据。
   */
  private colorFor: ((cat: string | null | undefined) => string) | null = null;
  /** 设备 → 回放光标颜色（src → 颜色，null = 本机）。statsMain 注入。 */
  private deviceColorFor: ((src: string | null | undefined) => string) | null = null;
  /** 每台设备的轨迹子序列（多设备时各自推进、各自一个光标）。 */
  private tracks: DeviceTrack[] = [];
  /** 数据里是否混有 ≥2 台设备（决定单光标还是多光标模式）。 */
  private multiDevice = false;
  /** 静态背景（网格 + 全量淡色路线）离屏缓存，避免回放时每帧重绘数万条底图线段。 */
  private bgCanvas: HTMLCanvasElement | null = null;
  private bgKey = '';
  private bgDirty = true;

  constructor(
    canvas: HTMLCanvasElement,
    private readonly onTick?: (info: TrailTick) => void,
  ) {
    this.canvas = canvas;
    const ctx = canvas.getContext('2d');
    if (!ctx) throw new Error('canvas 2d 不可用');
    this.ctx = ctx;
    this.palette = currentPalette();
    if (typeof ResizeObserver !== 'undefined') {
      this.resizeObserver = new ResizeObserver(() => this.draw());
      this.resizeObserver.observe(canvas);
    } else {
      window.addEventListener('resize', () => this.draw());
    }
    this.draw();
  }

  get pointCount(): number {
    return this.points.length;
  }

  /** 注入分类着色函数。传入 null 恢复单色。 */
  setCategoryColors(fn: ((cat: string | null | undefined) => string) | null): void {
    this.colorFor = fn;
    if (!this.playing) this.draw();
  }

  /** 注入设备光标着色函数（src → 颜色，null = 本机）。仅多设备回放时生效。 */
  setDeviceColors(fn: ((src: string | null | undefined) => string) | null): void {
    this.deviceColorFor = fn;
    if (!this.playing) this.draw();
  }

  get isPlaying(): boolean {
    return this.playing;
  }

  get speedValue(): number {
    return this.speed;
  }

  setPoints(points: TrailPoint[]): void {
    this.stop();
    this.points = points
      .filter((p) => Number.isFinite(p.t) && Number.isFinite(p.x) && Number.isFinite(p.y))
      .sort((a, b) => a.t - b.t);
    this.vtimes = new Array(this.points.length);
    this.breaks = new Array(this.points.length).fill(false);
    let virtual = 0;
    let minX = Infinity;
    let maxX = -Infinity;
    let minY = Infinity;
    let maxY = -Infinity;
    for (let i = 0; i < this.points.length; i++) {
      const p = this.points[i];
      if (i > 0) {
        const prev = this.points[i - 1];
        const realGap = Math.max(0, p.t - prev.t);
        virtual += Math.min(MAX_GAP_MS, realGap);
        // 断线条件 1：中间空了太久（可能是屏幕另一头）。
        // 断线条件 2：换了机器——两台机器的时间轴是交错混在一起的，
        // 中间即使只隔 100ms 也是从 A 机跳到 B 机，照连就是假轨迹。
        if (realGap > BREAK_MS || (p.src ?? null) !== (prev.src ?? null)) {
          this.breaks[i] = true;
        }
      }
      this.vtimes[i] = virtual;
      if (p.x < minX) minX = p.x;
      if (p.x > maxX) maxX = p.x;
      if (p.y < minY) minY = p.y;
      if (p.y > maxY) maxY = p.y;
    }
    this.total = virtual;
    // 拆出每台设备的子序列：多设备回放时各设备按共享时间轴独立推进、
    // 各自一个光标；子序列内部只按设备自己的间隔断线。
    const byDev = new Map<string, number[]>();
    for (let i = 0; i < this.points.length; i++) {
      const key = this.points[i].src ?? '';
      let arr = byDev.get(key);
      if (!arr) {
        arr = [];
        byDev.set(key, arr);
      }
      arr.push(i);
    }
    this.tracks = [...byDev.entries()].map(([key, idx]) => ({
      key,
      idx,
      breaks: idx.map((pointIdx, j) => {
        if (j === 0) return false;
        return Math.max(0, this.points[pointIdx].t - this.points[idx[j - 1]].t) > BREAK_MS;
      }),
    }));
    this.multiDevice = this.tracks.length > 1;
    if (!Number.isFinite(minX)) {
      this.bounds = { minX: 0, maxX: 1, minY: 0, maxY: 1 };
    } else {
      // 单点或一条直线时给一点厚度，避免除零后画出屏幕
      const padX = Math.max(24, (maxX - minX) * 0.04);
      const padY = Math.max(24, (maxY - minY) * 0.04);
      this.bounds = {
        minX: minX - padX,
        maxX: maxX + padX,
        minY: minY - padY,
        maxY: maxY + padY,
      };
    }
    this.cursorMs = 0;
    this.bgDirty = true;
    this.draw();
    this.emitTick();
  }

  setSpeed(speed: number): void {
    this.speed = Math.min(240, Math.max(0.25, speed));
  }

  refreshTheme(): void {
    this.palette = currentPalette();
    this.bgDirty = true;
    this.draw();
  }

  destroy(): void {
    this.pause();
    this.resizeObserver?.disconnect();
    this.resizeObserver = null;
    this.bgCanvas = null;
  }

  play(): void {
    if (this.points.length < 2) return;
    if (this.cursorMs >= this.total) this.cursorMs = 0;
    if (this.playing) return;
    this.playing = true;
    this.lastFrame = 0;
    this.raf = requestAnimationFrame(this.tick);
    this.emitTick();
  }

  pause(): void {
    if (!this.playing) return;
    this.playing = false;
    if (this.raf) cancelAnimationFrame(this.raf);
    this.raf = 0;
    this.emitTick();
  }

  stop(): void {
    this.pause();
    this.cursorMs = 0;
    this.draw();
    this.emitTick();
  }

  /** fraction: 0..1 */
  seek(fraction: number): void {
    const f = Math.min(1, Math.max(0, fraction));
    this.cursorMs = this.total * f;
    this.draw();
    this.emitTick();
  }

  get progress(): number {
    return this.total > 0 ? this.cursorMs / this.total : 0;
  }

  private tick = (now: number): void => {
    if (!this.playing) return;
    const dt = this.lastFrame ? Math.min(64, now - this.lastFrame) : 16;
    this.lastFrame = now;
    this.cursorMs = Math.min(this.total, this.cursorMs + dt * this.speed);
    this.draw();
    this.emitTick();
    if (this.cursorMs >= this.total) {
      this.playing = false;
      this.raf = 0;
      return;
    }
    this.raf = requestAnimationFrame(this.tick);
  };

  private emitTick(): void {
    if (!this.onTick) return;
    this.onTick({
      timeMs: this.timeAt(this.cursorMs),
      progress: this.progress,
      playing: this.playing,
    });
  }

  /** 虚拟时间 → 真实时间戳（取所在区间的起点，足够精确到秒）。 */
  private timeAt(virtual: number): number {
    const idx = this.indexAt(virtual);
    return this.points[Math.min(idx, this.points.length - 1)]?.t ?? 0;
  }

  private indexAt(virtual: number): number {
    if (!this.vtimes.length) return 0;
    let lo = 0;
    let hi = this.vtimes.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (this.vtimes[mid] < virtual) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  private project(w: number, h: number) {
    const pad = 18;
    const sw = Math.max(1, w - pad * 2);
    const sh = Math.max(1, h - pad * 2);
    const bw = Math.max(1, this.bounds.maxX - this.bounds.minX);
    const bh = Math.max(1, this.bounds.maxY - this.bounds.minY);
    const scale = Math.min(sw / bw, sh / bh);
    const ox = pad + (sw - bw * scale) / 2 - this.bounds.minX * scale;
    const oy = pad + (sh - bh * scale) / 2 - this.bounds.minY * scale;
    return {
      x: (v: number) => ox + v * scale,
      y: (v: number) => oy + v * scale,
      scale,
    };
  }

  /** 沿 points[from..=to] 描一条折线，遇到 breaks 处断开（不起笔，直接 moveTo）。 */
  private tracePath(
    from: number,
    to: number,
    proj: { x: (v: number) => number; y: (v: number) => number },
  ): void {
    const ctx = this.ctx;
    ctx.beginPath();
    let started = false;
    for (let i = from; i <= to; i++) {
      const p = this.points[i];
      if (!started || this.breaks[i]) {
        ctx.moveTo(proj.x(p.x), proj.y(p.y));
        started = true;
      } else {
        ctx.lineTo(proj.x(p.x), proj.y(p.y));
      }
    }
  }

  /** 两个采样点是否属于同一分类（null 视为同一类，段间不因它断开）。 */
  private sameCat(a: number, b: number): boolean {
    return (this.points[a].cat ?? null) === (this.points[b].cat ?? null);
  }

  /**
   * 分类着色的描线：按 cat 变化 / breaks 把 [from..to] 切成小段，
   * 每段用段首点的分类颜色单独 stroke。未注入 colorFor 时退化为单色。
   */
  private strokeColoredPath(
    from: number,
    to: number,
    proj: { x: (v: number) => number; y: (v: number) => number },
    alpha: number,
    width: number,
  ): void {
    const ctx = this.ctx;
    if (!this.colorFor) {
      ctx.beginPath();
      this.tracePath(from, to, proj);
      ctx.globalAlpha = alpha;
      ctx.lineWidth = width;
      ctx.strokeStyle = this.palette.accent;
      ctx.stroke();
      ctx.globalAlpha = 1;
      return;
    }
    ctx.lineJoin = 'round';
    let segStart = from;
    const flush = (a: number, b: number): void => {
      if (b <= a) return;
      ctx.beginPath();
      this.tracePath(a, b, proj);
      ctx.globalAlpha = alpha;
      ctx.lineWidth = width;
      ctx.strokeStyle = this.colorFor!(this.points[a].cat);
      ctx.stroke();
    };
    for (let i = from + 1; i <= to; i++) {
      if (this.breaks[i] || !this.sameCat(i - 1, i)) {
        flush(segStart, i - 1);
        segStart = i;
      }
    }
    flush(segStart, to);
    ctx.globalAlpha = 1;
  }

  /** 设备子序列在共享时间轴上的播放头：idx 中 ≤ mergedHead 的元素个数。 */
  private trackHead(track: DeviceTrack, mergedHead: number): number {
    let lo = 0;
    let hi = track.idx.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (track.idx[mid] <= mergedHead) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  /** 沿设备自己的子序列描折线（idx 是 points 下标列表，按 breaks 断开）。 */
  private traceIdxPath(
    idx: number[],
    from: number,
    to: number,
    breaks: boolean[],
    proj: Proj,
  ): void {
    const ctx = this.ctx;
    ctx.beginPath();
    let started = false;
    for (let j = from; j <= to; j++) {
      const p = this.points[idx[j]];
      if (!started || breaks[j]) {
        ctx.moveTo(proj.x(p.x), proj.y(p.y));
        started = true;
      } else {
        ctx.lineTo(proj.x(p.x), proj.y(p.y));
      }
    }
  }

  /**
   * 多设备：一台设备已播放部分的分类着色描线。段切分只看设备自身的
   * 断线与分类变化——跨机断线在设备子序列里天然不存在。
   */
  private strokeDeviceColoredPath(
    track: DeviceTrack,
    count: number,
    proj: Proj,
    alpha: number,
    width: number,
  ): void {
    const ctx = this.ctx;
    if (!this.colorFor) {
      ctx.beginPath();
      this.traceIdxPath(track.idx, 0, count - 1, track.breaks, proj);
      ctx.globalAlpha = alpha;
      ctx.lineWidth = width;
      ctx.strokeStyle = this.palette.accent;
      ctx.stroke();
      ctx.globalAlpha = 1;
      return;
    }
    ctx.lineJoin = 'round';
    let segStart = 0;
    const flush = (a: number, b: number): void => {
      if (b <= a) return;
      ctx.beginPath();
      this.traceIdxPath(track.idx, a, b, track.breaks, proj);
      ctx.globalAlpha = alpha;
      ctx.lineWidth = width;
      ctx.strokeStyle = this.colorFor!(this.points[track.idx[a]].cat);
      ctx.stroke();
    };
    for (let j = 1; j < count; j++) {
      const catBreak =
        (this.points[track.idx[j - 1]].cat ?? null) !== (this.points[track.idx[j]].cat ?? null);
      if (track.breaks[j] || catBreak) {
        flush(segStart, j - 1);
        segStart = j;
      }
    }
    flush(segStart, count - 1);
    ctx.globalAlpha = 1;
  }

  /** 多设备：一台设备的尾迹（其子序列最后若干段，alpha 递增，颜色跟分类）。 */
  private strokeDeviceTail(track: DeviceTrack, count: number, proj: Proj): void {
    const ctx = this.ctx;
    const tailStart = Math.max(1, count - TAIL_SEGMENTS);
    const chunks = 16;
    const per = Math.max(1, Math.ceil((count - tailStart) / chunks));
    for (let c = 0; c < chunks; c++) {
      const from = tailStart + c * per;
      const to = Math.min(count - 1, from + per);
      if (to <= from) break;
      const alpha = 0.06 + (0.9 * (c + 1)) / chunks;
      ctx.strokeStyle = this.colorFor
        ? this.colorFor(this.points[track.idx[Math.max(0, from - 1)]].cat)
        : this.palette.accent;
      ctx.globalAlpha = alpha;
      ctx.lineWidth = 1.4 + (1.4 * (c + 1)) / chunks;
      ctx.lineCap = 'round';
      this.traceIdxPath(track.idx, from - 1, to, track.breaks, proj);
      ctx.stroke();
    }
    ctx.globalAlpha = 1;
  }

  private ensureBgCache(
    w: number,
    h: number,
    dpr: number,
    proj: { x: (v: number) => number; y: (v: number) => number } | null,
  ): HTMLCanvasElement | null {
    const pxW = Math.round(w * dpr);
    const pxH = Math.round(h * dpr);
    const key = `${pxW}x${pxH}@${dpr}:${this.points.length}`;
    if (!this.bgCanvas) {
      this.bgCanvas = document.createElement('canvas');
      this.bgDirty = true;
    }
    if (this.bgDirty || this.bgKey !== key) {
      this.bgCanvas.width = pxW;
      this.bgCanvas.height = pxH;
      const bctx = this.bgCanvas.getContext('2d');
      if (!bctx) return null;
      bctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      bctx.clearRect(0, 0, w, h);
      bctx.fillStyle = this.palette.bg;
      bctx.fillRect(0, 0, w, h);
      bctx.strokeStyle = this.palette.grid;
      bctx.lineWidth = 1;
      bctx.beginPath();
      for (let i = 1; i < 8; i++) {
        const x = (w * i) / 8;
        bctx.moveTo(x, 0);
        bctx.lineTo(x, h);
      }
      for (let i = 1; i < 5; i++) {
        const y = (h * i) / 5;
        bctx.moveTo(0, y);
        bctx.lineTo(w, y);
      }
      bctx.stroke();

      // 1) 整段淡色路线（仅点集/尺寸/主题变更时重绘一次）
      if (proj && this.points.length > 1) {
        bctx.strokeStyle = this.palette.route;
        bctx.lineWidth = 1;
        bctx.beginPath();
        let started = false;
        for (let i = 0; i < this.points.length; i++) {
          const p = this.points[i];
          if (!started || this.breaks[i]) {
            bctx.moveTo(proj.x(p.x), proj.y(p.y));
            started = true;
          } else {
            bctx.lineTo(proj.x(p.x), proj.y(p.y));
          }
        }
        bctx.stroke();
      }
      this.bgKey = key;
      this.bgDirty = false;
    }
    return this.bgCanvas;
  }

  private draw(): void {
    const canvas = this.canvas;
    const dpr = window.devicePixelRatio || 1;
    const w = canvas.clientWidth || 640;
    const h = canvas.clientHeight || 360;
    if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
      canvas.width = Math.round(w * dpr);
      canvas.height = Math.round(h * dpr);
    }
    const ctx = this.ctx;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, w, h);

    if (this.points.length === 0) {
      const bg = this.ensureBgCache(w, h, dpr, null);
      if (bg) ctx.drawImage(bg, 0, 0, w, h);
      ctx.fillStyle = this.palette.text;
      ctx.font = '12px "Segoe UI", system-ui, sans-serif';
      ctx.textAlign = 'center';
      ctx.fillText('这段时间没有轨迹采样', w / 2, h / 2);
      return;
    }

    const proj = this.project(w, h);
    const bg = this.ensureBgCache(w, h, dpr, proj);
    if (bg) {
      ctx.drawImage(bg, 0, 0, w, h);
    }

    const mergedHead = this.indexAt(this.cursorMs);

    if (this.multiDevice) {
      // 多设备：每台设备沿共享时间轴独立推进，各自画已播放段、尾迹和光标。
      // 光标颜色 = 设备颜色（statsMain 注入，可在设备弹窗里手动配置）。
      for (const track of this.tracks) {
        const count = this.trackHead(track, mergedHead);
        if (count < 1) continue;
        const lastIdx = track.idx[count - 1];
        ctx.globalAlpha = 0.45;
        this.strokeDeviceColoredPath(track, count, proj, 0.45, 1.2);
        ctx.globalAlpha = 1;
        this.strokeDeviceTail(track, count, proj);
        const cur = this.points[lastIdx];
        const cx = proj.x(cur.x);
        const cy = proj.y(cur.y);
        const ccolor = this.deviceColorFor?.(cur.src) ?? this.palette.cursor;
        ctx.beginPath();
        ctx.fillStyle = ccolor;
        ctx.globalAlpha = 0.14;
        ctx.arc(cx, cy, 12, 0, Math.PI * 2);
        ctx.fill();
        ctx.globalAlpha = 1;
        ctx.beginPath();
        ctx.fillStyle = ccolor;
        ctx.arc(cx, cy, 4.2, 0, Math.PI * 2);
        ctx.fill();
        ctx.beginPath();
        ctx.strokeStyle = ccolor;
        ctx.globalAlpha = 0.5;
        ctx.lineWidth = 1;
        ctx.arc(cx, cy, 8, 0, Math.PI * 2);
        ctx.stroke();
        ctx.globalAlpha = 1;
      }
    } else {
      // 2) 已播放部分（分类着色：每段用该段采样时前台应用的分类色）
      if (mergedHead > 0) {
        this.strokeColoredPath(0, mergedHead, proj, 0.45, 1.2);
      }

      // 3) 尾迹：分段递增透明度，比逐段渐变便宜得多；颜色跟随块首的分类
      const tailStart = Math.max(1, mergedHead - TAIL_SEGMENTS);
      const chunks = 16;
      const per = Math.max(1, Math.ceil((mergedHead - tailStart) / chunks));
      for (let c = 0; c < chunks; c++) {
        const from = tailStart + c * per;
        const to = Math.min(mergedHead, from + per);
        if (to <= from) break;
        const alpha = 0.06 + (0.9 * (c + 1)) / chunks;
        ctx.strokeStyle = this.colorFor
          ? this.colorFor(this.points[Math.max(0, from - 1)].cat)
          : this.palette.accent;
        ctx.globalAlpha = alpha;
        ctx.lineWidth = 1.4 + (1.4 * (c + 1)) / chunks;
        ctx.lineCap = 'round';
        this.tracePath(from - 1, to, proj);
        ctx.stroke();
      }
      ctx.globalAlpha = 1;

      // 4) 光标
      const cur = this.points[Math.min(mergedHead, this.points.length - 1)];
      const cx = proj.x(cur.x);
      const cy = proj.y(cur.y);
      ctx.beginPath();
      ctx.fillStyle = this.palette.accentSoft;
      ctx.arc(cx, cy, 12, 0, Math.PI * 2);
      ctx.fill();
      ctx.beginPath();
      ctx.fillStyle = this.palette.cursor;
      ctx.arc(cx, cy, 4.2, 0, Math.PI * 2);
      ctx.fill();
      ctx.beginPath();
      ctx.strokeStyle = this.palette.cursor;
      ctx.globalAlpha = 0.5;
      ctx.lineWidth = 1;
      ctx.arc(cx, cy, 8, 0, Math.PI * 2);
      ctx.stroke();
      ctx.globalAlpha = 1;
    }

    // 5) 左下角比例尺提示（1 屏宽约等于多少像素）
    ctx.fillStyle = this.palette.text;
    ctx.font = '10px "Cascadia Mono", Consolas, monospace';
    ctx.textAlign = 'left';
    ctx.fillText(`${this.points.length} 个采样点 · 缩放 1:${(1 / proj.scale).toFixed(1)}`, 10, h - 10);
  }
}
