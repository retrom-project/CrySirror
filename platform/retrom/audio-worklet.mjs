// SPDX-License-Identifier: MPL-2.0
// Retrom CrySirror AudioWorkletProcessor: plays interleaved stereo 48 kHz Float32 PCM
// pushed from the dedicated engine Worker with:
// - Contiguous allocation-free circular ring buffer (1.0 s capacity)
// - 80 ms prefill jitter cushion to absorb multi-frame decode/network/GPU jitter
// - Exact 1:1 passthrough at 48 kHz inside deadband + C1-continuous 4-point
//   Catmull-Rom resampling for any host AudioContext sampleRate (e.g. 44.1 / 96 kHz)
//   and subtle dynamic rate control to eliminate long-term crystal clock drift
// - Smooth 128-frame micro-fadeout / micro-fadein on extreme underruns and
//   128-frame crossfade on extreme overflows so waveform discontinuities never click.

export const INPUT_SAMPLE_RATE = 48000;
export const CAPACITY_FRAMES = 48000; // 1.0 s at 48 kHz
export const PREFILL_FRAMES = 3840; // 80 ms jitter cushion
export const LOW_WATER_FRAMES = 2400; // 50 ms gentle slow-down threshold
export const HIGH_WATER_FRAMES = 6720; // 140 ms gentle catch-up threshold
export const MAX_QUEUED_FRAMES = 24000; // 500 ms hard latency cap
export const FADE_FRAMES = 128; // ~2.67 ms de-click ramp / crossfade

function catmullRom(y0, y1, y2, y3, t) {
  const c0 = y1;
  const c1 = 0.5 * (y2 - y0);
  const c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
  const c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
  return ((c3 * t + c2) * t + c1) * t + c0;
}

function sanitizeSample(v) {
  if (!Number.isFinite(v)) return 0;
  if (v > 1) return 1;
  if (v < -1) return -1;
  return v;
}

export class CrySirrorAudioRing {
  constructor({
    inputSampleRate = INPUT_SAMPLE_RATE,
    outputSampleRate = INPUT_SAMPLE_RATE,
    capacityFrames = CAPACITY_FRAMES,
    prefillFrames = PREFILL_FRAMES,
    lowWaterFrames = LOW_WATER_FRAMES,
    highWaterFrames = HIGH_WATER_FRAMES,
    maxQueuedFrames = MAX_QUEUED_FRAMES,
  } = {}) {
    this.inputSampleRate = inputSampleRate > 0 ? inputSampleRate : INPUT_SAMPLE_RATE;
    this.outputSampleRate = outputSampleRate > 0 ? outputSampleRate : INPUT_SAMPLE_RATE;
    this.capacity = Math.max(1024, capacityFrames | 0);
    this.prefillFrames = Math.max(0, Math.min(prefillFrames | 0, this.capacity - 256));
    this.lowWaterFrames = Math.max(256, Math.min(lowWaterFrames | 0, this.prefillFrames));
    this.highWaterFrames = Math.max(
      this.prefillFrames + 512,
      Math.min(highWaterFrames | 0, this.capacity - 512),
    );
    this.maxQueuedFrames = Math.max(
      this.highWaterFrames + 512,
      Math.min(maxQueuedFrames | 0, this.capacity),
    );

    this.ring = new Float32Array(this.capacity * 2);
    this.xfadeOldL = new Float32Array(FADE_FRAMES);
    this.xfadeOldR = new Float32Array(FADE_FRAMES);

    this.read = 0;
    this.write = 0;
    this.queued = 0;
    this.phase = 0;
    this.prevL = 0;
    this.prevR = 0;
    this.lastOutL = 0;
    this.lastOutR = 0;

    this.priming = this.prefillFrames > 0;
    this.inUnderrun = false;
    this.fadeInPos = FADE_FRAMES;
    this.underrunDecay = 0;
    this.underrunStartL = 0;
    this.underrunStartR = 0;
    this.xfadeRemaining = 0;
    this.xfadeLen = 0;

    this.underrunEvents = 0;
    this.underrunFrames = 0;
    this.overflowEvents = 0;
    this.droppedFrames = 0;
    this.totalOutputFrames = 0;
    this.peak = 0;
  }

  clear() {
    this.read = 0;
    this.write = 0;
    this.queued = 0;
    this.phase = 0;
    this.prevL = 0;
    this.prevR = 0;
    this.priming = this.prefillFrames > 0;
    this.inUnderrun = false;
    this.fadeInPos = 0;
    if (Math.abs(this.lastOutL) > 1e-5 || Math.abs(this.lastOutR) > 1e-5) {
      this.underrunStartL = this.lastOutL;
      this.underrunStartR = this.lastOutR;
      this.underrunDecay = FADE_FRAMES;
    } else {
      this.underrunDecay = 0;
    }
    this.xfadeRemaining = 0;
    this.xfadeLen = 0;
  }

  push(chunk) {
    if (!(chunk instanceof Float32Array) || chunk.length < 2) return;
    let srcFrames = chunk.length >>> 1;
    let srcStart = 0;

    // If a single push exceeds ring capacity, retain the newest tail.
    if (srcFrames > this.capacity) {
      const skip = srcFrames - this.capacity;
      srcStart = skip;
      srcFrames = this.capacity;
      this.overflowEvents += 1;
      this.droppedFrames += skip;
    }

    // Ensure space in the circular buffer before writing.
    const free = this.capacity - this.queued;
    if (srcFrames > free) {
      const needDrop = srcFrames - free;
      this._trimOldest(needDrop);
    }

    // Copy interleaved stereo frames with wraparound.
    const cap = this.capacity;
    const first = Math.min(srcFrames, cap - this.write);
    const firstSamples = first * 2;
    this.ring.set(
      chunk.subarray(srcStart * 2, srcStart * 2 + firstSamples),
      this.write * 2,
    );
    const second = srcFrames - first;
    if (second > 0) {
      this.ring.set(
        chunk.subarray((srcStart + first) * 2, (srcStart + srcFrames) * 2),
        0,
      );
    }
    this.write = (this.write + srcFrames) % cap;
    this.queued += srcFrames;

    // Bound maximum queued latency smoothly without hard mid-chunk discontinuities.
    if (this.queued > this.maxQueuedFrames) {
      const target = Math.max(this.prefillFrames, FADE_FRAMES * 2);
      const excess = this.queued - target;
      if (excess > 0) {
        this._trimOldest(excess);
      }
    }
  }

  _trimOldest(dropFrames) {
    const drop = Math.min(dropFrames, this.queued);
    if (drop <= 0) return;
    const cap = this.capacity;

    // Capture a short crossfade tail from the active read head before advancing,
    // so even an extreme latency trim is click-free.
    if (!this.priming && this.xfadeRemaining === 0 && this.queued >= 2) {
      const n = Math.min(FADE_FRAMES, this.queued);
      for (let i = 0; i < n; i += 1) {
        const idx = ((this.read + i) % cap) * 2;
        this.xfadeOldL[i] = this.ring[idx];
        this.xfadeOldR[i] = this.ring[idx + 1];
      }
      this.xfadeLen = n;
      this.xfadeRemaining = n;
    }

    const prevIdx = ((this.read + drop - 1) % cap) * 2;
    this.prevL = this.ring[prevIdx];
    this.prevR = this.ring[prevIdx + 1];
    this.read = (this.read + drop) % cap;
    this.queued -= drop;
    this.phase = 0;
    this.overflowEvents += 1;
    this.droppedFrames += drop;
  }

  _effectiveStep() {
    const base = this.inputSampleRate / this.outputSampleRate;
    if (this.queued > this.highWaterFrames) {
      // Gentle catch-up up to +0.5% (< 9 cents, inaudible) to absorb clock skew.
      const over = Math.min(1, (this.queued - this.highWaterFrames) / 4800);
      return base * (1 + 0.005 * over);
    }
    if (this.queued < this.lowWaterFrames && this.queued > FADE_FRAMES) {
      // Gentle slowdown down to -0.3% to widen margin on transient jitter.
      const under = Math.min(1, (this.lowWaterFrames - this.queued) / this.lowWaterFrames);
      return base * (1 - 0.003 * under);
    }
    return base;
  }

  render(left, right) {
    const cap = this.capacity;
    const ring = this.ring;
    const outLen = left.length;

    for (let i = 0; i < outLen; i += 1) {
      if (this.priming) {
        if (this.queued >= this.prefillFrames && this.underrunDecay === 0) {
          this.priming = false;
          this.inUnderrun = false;
          this.fadeInPos = 0;
          this.prevL = 0;
          this.prevR = 0;
        } else {
          if (this.inUnderrun) {
            this.underrunFrames += 1;
          }
          let outL = 0;
          let outR = 0;
          if (this.underrunDecay > 0) {
            this.underrunDecay -= 1;
            const t = this.underrunDecay / FADE_FRAMES;
            outL = this.underrunStartL * t;
            outR = this.underrunStartR * t;
          }
          left[i] = outL;
          if (right) right[i] = outR;
          this.lastOutL = outL;
          this.lastOutR = outR;
          this.totalOutputFrames += 1;
          continue;
        }
      }

      if (this.queued === 0) {
        this.underrunFrames += 1;
        if (!this.inUnderrun) {
          this.underrunEvents += 1;
          this.inUnderrun = true;
          this.underrunStartL = this.lastOutL;
          this.underrunStartR = this.lastOutR;
          this.underrunDecay = FADE_FRAMES;
        }
        this.priming = this.prefillFrames > 0;
        this.phase = 0;
        this.xfadeRemaining = 0;
        let outL = 0;
        let outR = 0;
        if (this.underrunDecay > 0) {
          this.underrunDecay -= 1;
          const t = this.underrunDecay / FADE_FRAMES;
          outL = this.underrunStartL * t;
          outR = this.underrunStartR * t;
        }
        left[i] = outL;
        if (right) right[i] = outR;
        this.lastOutL = outL;
        this.lastOutR = outR;
        this.totalOutputFrames += 1;
        continue;
      }

      if (this.inUnderrun) {
        this.inUnderrun = false;
        this.fadeInPos = 0;
      }

      const r0 = this.read;
      const base0 = r0 * 2;
      let sL = ring[base0];
      let sR = ring[base0 + 1];

      if (this.phase > 0) {
        const t = this.phase;
        const y0L = this.prevL;
        const y0R = this.prevR;
        const y1L = sL;
        const y1R = sR;
        const r1 = this.queued >= 2 ? (r0 + 1) % cap : r0;
        const y2L = ring[r1 * 2];
        const y2R = ring[r1 * 2 + 1];
        const r2 = this.queued >= 3 ? (r0 + 2) % cap : r1;
        const y3L = ring[r2 * 2];
        const y3R = ring[r2 * 2 + 1];
        sL = catmullRom(y0L, y1L, y2L, y3L, t);
        sR = catmullRom(y0R, y1R, y2R, y3R, t);
      }

      if (this.xfadeRemaining > 0) {
        const pos = this.xfadeLen - this.xfadeRemaining;
        const alpha = (pos + 1) / (this.xfadeLen + 1);
        sL = this.xfadeOldL[pos] * (1 - alpha) + sL * alpha;
        sR = this.xfadeOldR[pos] * (1 - alpha) + sR * alpha;
        this.xfadeRemaining -= 1;
      }

      if (this.fadeInPos < FADE_FRAMES) {
        const g = (this.fadeInPos + 1) / FADE_FRAMES;
        sL *= g;
        sR *= g;
        this.fadeInPos += 1;
      }

      sL = sanitizeSample(sL);
      sR = sanitizeSample(sR);

      left[i] = sL;
      if (right) right[i] = sR;
      this.lastOutL = sL;
      this.lastOutR = sR;
      const absL = Math.abs(sL);
      const absR = Math.abs(sR);
      if (absL > this.peak) this.peak = absL;
      if (absR > this.peak) this.peak = absR;
      this.totalOutputFrames += 1;

      const step = this._effectiveStep();
      this.phase += step;
      const adv = Math.floor(this.phase);
      if (adv > 0) {
        const actual = Math.min(adv, this.queued);
        const lastIdx = ((this.read + actual - 1) % cap) * 2;
        this.prevL = ring[lastIdx];
        this.prevR = ring[lastIdx + 1];
        this.read = (this.read + actual) % cap;
        this.queued -= actual;
        this.phase -= actual;
        if (this.queued === 0) {
          this.phase = 0;
        }
      }
    }
  }

  stats() {
    return {
      queuedFrames: this.queued,
      capacityFrames: this.capacity,
      inputSampleRate: this.inputSampleRate,
      sampleRate: this.outputSampleRate,
      priming: this.priming,
      underrunEvents: this.underrunEvents,
      underrunFrames: this.underrunFrames,
      overflowEvents: this.overflowEvents,
      droppedFrames: this.droppedFrames,
      totalOutputFrames: this.totalOutputFrames,
      peak: this.peak,
    };
  }
}

export { CrySirrorAudioRing as QlieAudioRing };

if (typeof AudioWorkletProcessor === "function" && typeof registerProcessor === "function") {
  class CrySirrorAudioOutput extends AudioWorkletProcessor {
    constructor(options) {
      super();
      const inputSampleRate = options?.processorOptions?.inputSampleRate ?? INPUT_SAMPLE_RATE;
      this.ring = new CrySirrorAudioRing({
        inputSampleRate,
        outputSampleRate: typeof sampleRate === "number" && sampleRate > 0 ? sampleRate : INPUT_SAMPLE_RATE,
      });
      this.feed = null;
      this.port.onmessage = (event) => {
        if (event.data?.port) {
          this.feed = event.data.port;
          this.feed.onmessage = (msg) => {
            this.ring.push(msg.data);
          };
        } else if (event.data?.type === "clear") {
          this.ring.clear();
        } else if (event.data?.type === "stats") {
          this.port.postMessage({ type: "stats", ...this.ring.stats() });
        }
      };
    }

    process(_inputs, outputs) {
      const output = outputs[0];
      if (!output || output.length === 0) return true;
      this.ring.render(output[0], output[1]);
      return true;
    }
  }

  registerProcessor("crysirror-output", CrySirrorAudioOutput);
}
