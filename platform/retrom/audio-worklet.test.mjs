import test from "node:test";
import assert from "node:assert/strict";
import {
  FADE_FRAMES,
  INPUT_SAMPLE_RATE,
  PREFILL_FRAMES,
  QlieAudioRing,
} from "./audio-worklet.mjs";

function makeSineInterleaved(freqHz, sampleRate, startFrame, count, amp = 0.5) {
  const out = new Float32Array(count * 2);
  for (let i = 0; i < count; i += 1) {
    const phase = (2 * Math.PI * freqHz * (startFrame + i)) / sampleRate;
    const v = Math.sin(phase) * amp;
    out[i * 2] = v;
    out[i * 2 + 1] = -v;
  }
  return out;
}

function measureZeroCrossingHz(samples, sampleRate) {
  let crossings = 0;
  for (let i = 1; i < samples.length; i += 1) {
    if ((samples[i - 1] < 0) !== (samples[i] < 0)) crossings += 1;
  }
  return crossings / 2 / (samples.length / sampleRate);
}

test("QlieAudioRing plays continuous 48 kHz sine across jittery 60 Hz pushes & 55 ms stalls with zero underruns or clicks", () => {
  const ring = new QlieAudioRing({
    inputSampleRate: 48000,
    outputSampleRate: 48000,
  });

  // Prime with 5 ticks of 16..17 ms (48 frames/ms), then simulate 3 seconds of jittery 60Hz
  // including periodic 55 ms stalls absorbed cleanly by the 80 ms jitter cushion.
  let pushedFrames = 0;
  const outputL = [];
  const outputR = [];
  const qL = new Float32Array(128);
  const qR = new Float32Array(128);

  // Initial prime push (96 ms)
  const prime = makeSineInterleaved(440, 48000, pushedFrames, 4608, 0.5);
  ring.push(prime);
  pushedFrames += 4608;

  let accumIn = 0;
  let stallCountdown = 0;
  let deferredFrames = 0;
  for (let q = 0; q < 1125; q += 1) {
    // Render 128 output frames (2.667 ms)
    ring.render(qL, qR);
    for (let i = 0; i < 128; i += 1) {
      outputL.push(qL[i]);
      outputR.push(qR[i]);
    }

    // Worker pushes every ~16.67 ms (every 6-7 quanta), with a 55 ms stall every 200 quanta.
    accumIn += 128;
    if (q > 0 && q % 200 === 0) {
      stallCountdown = 20; // 20 * 2.667 ms = 53.3 ms stall
    }
    if (stallCountdown > 0) {
      stallCountdown -= 1;
      deferredFrames += 128;
      accumIn -= 128;
      if (stallCountdown === 0) {
        ring.push(makeSineInterleaved(440, 48000, pushedFrames, deferredFrames, 0.5));
        pushedFrames += deferredFrames;
        deferredFrames = 0;
      }
    } else if (accumIn >= 800) {
      ring.push(makeSineInterleaved(440, 48000, pushedFrames, accumIn, 0.5));
      pushedFrames += accumIn;
      accumIn = 0;
    }
  }

  const st = ring.stats();
  assert.equal(st.underrunEvents, 0);
  assert.equal(st.underrunFrames, 0);
  assert.equal(st.overflowEvents, 0);
  assert.equal(st.droppedFrames, 0);

  // Skip initial 128-frame fade-in, verify zero discontinuity clicks and exact 440 Hz pitch.
  const steady = outputL.slice(FADE_FRAMES + 16);
  let maxD1 = 0;
  for (let i = 1; i < steady.length; i += 1) {
    const d = Math.abs(steady[i] - steady[i - 1]);
    if (d > maxD1) maxD1 = d;
  }
  assert.ok(maxD1 < 0.045, `expected smooth 440Hz sine (maxD1 < 0.045), got ${maxD1}`);
  const hz = measureZeroCrossingHz(steady, 48000);
  assert.ok(Math.abs(hz - 440) < 1.5, `expected ~440 Hz, got ${hz.toFixed(2)} Hz`);
});

test("QlieAudioRing resamples 48 kHz input to 44.1 kHz and 96 kHz AudioContexts without pitch shift or clicks", () => {
  for (const outRate of [44100, 96000]) {
    const ring = new QlieAudioRing({
      inputSampleRate: INPUT_SAMPLE_RATE,
      outputSampleRate: outRate,
    });
    let pushed = 0;
    // Prime 96 ms at 48 kHz
    ring.push(makeSineInterleaved(440, INPUT_SAMPLE_RATE, pushed, 4608, 0.5));
    pushed += 4608;

    const qL = new Float32Array(128);
    const qR = new Float32Array(128);
    const out = [];
    const totalQuanta = Math.floor((outRate * 2) / 128); // 2 seconds
    let inputCredit = 0;
    for (let q = 0; q < totalQuanta; q += 1) {
      ring.render(qL, qR);
      for (let i = 0; i < 128; i += 1) out.push(qL[i]);
      inputCredit += (128 * INPUT_SAMPLE_RATE) / outRate;
      if (inputCredit >= 800) {
        const take = Math.floor(inputCredit);
        ring.push(makeSineInterleaved(440, INPUT_SAMPLE_RATE, pushed, take, 0.5));
        pushed += take;
        inputCredit -= take;
      }
    }

    const st = ring.stats();
    assert.equal(st.underrunEvents, 0, `outRate=${outRate} had underruns`);
    assert.equal(st.overflowEvents, 0, `outRate=${outRate} had overflows`);

    const steady = out.slice(FADE_FRAMES + 64);
    const hz = measureZeroCrossingHz(steady, outRate);
    assert.ok(
      Math.abs(hz - 440) < 1.5,
      `outRate=${outRate}: expected 440 Hz pitch, got ${hz.toFixed(2)} Hz`,
    );
    let maxD1 = 0;
    const expectedStep = (2 * Math.PI * 440) / outRate * 0.5;
    for (let i = 1; i < steady.length; i += 1) {
      const d = Math.abs(steady[i] - steady[i - 1]);
      if (d > maxD1) maxD1 = d;
    }
    assert.ok(
      maxD1 < expectedStep * 1.6,
      `outRate=${outRate}: discontinuity detected maxD1=${maxD1.toFixed(5)} vs expectedStep=${expectedStep.toFixed(5)}`,
    );
  }
});

test("QlieAudioRing de-clicks extreme underrun & extreme overflow and sanitizes non-finite/out-of-range samples", () => {
  const ring = new QlieAudioRing({
    inputSampleRate: 48000,
    outputSampleRate: 48000,
    prefillFrames: PREFILL_FRAMES,
  });

  // Push exact prefill + 256 frames of DC-offset sine so buffer drains mid-wave.
  const firstBatch = makeSineInterleaved(440, 48000, 0, PREFILL_FRAMES + 256, 0.6);
  // Inject NaN and >1.0 spike inside first chunk to verify sanitization.
  firstBatch[2000] = Number.NaN;
  firstBatch[2001] = 2.5;
  ring.push(firstBatch);

  const qL = new Float32Array(128);
  const qR = new Float32Array(128);
  const drained = [];
  // Drain past empty to force underrun + smooth decay to 0.
  for (let q = 0; q < 40; q += 1) {
    ring.render(qL, qR);
    for (let i = 0; i < 128; i += 1) {
      assert.ok(Number.isFinite(qL[i]) && Math.abs(qL[i]) <= 1);
      assert.ok(Number.isFinite(qR[i]) && Math.abs(qR[i]) <= 1);
      drained.push(qL[i]);
    }
  }
  const st1 = ring.stats();
  assert.equal(st1.underrunEvents, 1);
  assert.equal(st1.priming, true);
  // Verify the underrun transition decayed smoothly instead of snapping > 0.1 in 1 sample.
  const underrunStart = PREFILL_FRAMES + 256;
  for (let i = underrunStart - 4; i < underrunStart + FADE_FRAMES + 4; i += 1) {
    const d = Math.abs(drained[i] - drained[i - 1]);
    assert.ok(d < 0.06, `harsh underrun click at frame ${i}: d1=${d}`);
  }
  assert.equal(drained[underrunStart + FADE_FRAMES + 16], 0);

  // Now refill and trigger an extreme overflow (> 24000 frames) and verify smooth crossfade.
  ring.push(makeSineInterleaved(440, 48000, 0, PREFILL_FRAMES + 512, 0.5));
  ring.render(qL, qR); // exit priming
  ring.render(qL, qR);
  const beforeLast = qL[127];
  // Push 26,000 frames in one burst -> triggers overflow trim with 128-frame crossfade.
  ring.push(makeSineInterleaved(440, 48000, 1000, 26000, 0.5));
  const st2 = ring.stats();
  assert.ok(st2.overflowEvents >= 1);
  assert.ok(st2.queuedFrames <= 24000);
  ring.render(qL, qR);
  const seamJump = Math.abs(qL[0] - beforeLast);
  assert.ok(seamJump < 0.06, `overflow crossfade seam jumped by ${seamJump}`);
});
