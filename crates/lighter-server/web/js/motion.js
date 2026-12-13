// Motion system: one structure spring, one direct spring, one easing.

export const STRUCTURE = Object.freeze({ stiffness: 420, damping: 38, mass: 1 });
export const DIRECT = Object.freeze({ stiffness: 900, damping: 60, mass: 1 });

export const FADE_IN = 180;
export const FADE_OUT = 120;
export const HOVER_FADE = 120;
export const REDUCED_FADE = 80;
export const ROLL_MS = 140;
export const COUNT_UP_MS = 420;
export const STAGGER_MS = 8;
export const STAGGER_CAP_MS = 200;

export const easeOutQuint = (t) => 1 - (1 - t) ** 5;
export const easeInQuint = (t) => t ** 5;
export const clamp01 = (t) => (t < 0 ? 0 : t > 1 ? 1 : t);

const STEP = 1 / 480;
const MAX_DT = 1 / 20;

/** Damped spring integrated with fixed sub-steps (semi-implicit Euler), framerate independent. */
export class Spring {
  constructor(value = 0, params = STRUCTURE) {
    this.value = value;
    this.target = value;
    this.velocity = 0;
    this.params = params;
  }

  /** Move toward `target`; `snap` jumps there (reduced motion, first layout). */
  to(target, snap = false) {
    this.target = target;
    if (snap) {
      this.value = target;
      this.velocity = 0;
    }
    return this;
  }

  get settled() {
    const scale = Math.max(1, Math.abs(this.target));
    return Math.abs(this.value - this.target) < 1e-3 * scale && Math.abs(this.velocity) < 1e-2 * scale;
  }

  /** Advance by `dt` seconds; returns true while still moving. */
  step(dt) {
    if (this.settled) {
      this.value = this.target;
      this.velocity = 0;
      return false;
    }
    const { stiffness, damping, mass } = this.params;
    let remaining = Math.min(dt, MAX_DT);
    while (remaining > 0) {
      const h = Math.min(STEP, remaining);
      const force = -stiffness * (this.value - this.target) - damping * this.velocity;
      this.velocity += (force / mass) * h;
      this.value += this.velocity * h;
      remaining -= h;
    }
    if (this.settled) {
      this.value = this.target;
      this.velocity = 0;
      return false;
    }
    return true;
  }
}

/** Time-based tween with an easing, sampled from a monotonic clock in milliseconds. */
export class Tween {
  constructor(value = 0) {
    this.from = value;
    this.to = value;
    this.start = 0;
    this.duration = 0;
    this.ease = easeOutQuint;
    this.current = value;
  }

  /** Ease toward `target`; a target already reached or on its way is left alone (callers set every frame). */
  set(target, now, duration, ease = easeOutQuint) {
    if (target === this.to) return this;
    this.from = this.sample(now);
    this.to = target;
    this.start = now;
    this.duration = Math.max(0, duration);
    this.ease = ease;
    return this;
  }

  snap(value) {
    this.from = value;
    this.to = value;
    this.duration = 0;
    this.current = value;
    return this;
  }

  sample(now) {
    if (this.duration <= 0 || now - this.start >= this.duration) {
      this.current = this.to;
    } else {
      const t = clamp01((now - this.start) / this.duration);
      this.current = this.from + (this.to - this.from) * this.ease(t);
    }
    return this.current;
  }

  active(now) {
    return this.duration > 0 && now - this.start < this.duration;
  }
}

/** Per-item stagger delay: 8 ms each, the whole sequence capped at 200 ms. */
export function staggerDelay(index, count) {
  if (count <= 1) return 0;
  const step = Math.min(STAGGER_MS, STAGGER_CAP_MS / (count - 1));
  return index * step;
}
