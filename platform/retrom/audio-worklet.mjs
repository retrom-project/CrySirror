// SPDX-License-Identifier: MPL-2.0
// Retrom QLIE AudioWorkletProcessor: plays interleaved stereo 48 kHz Float32 PCM
// pushed from the dedicated QLIE Worker without blocking the audio render quantum.

const MAX_QUEUED_FRAMES = 24000; // ~500 ms at 48 kHz cap to bound latency

class QlieAudioOutput extends AudioWorkletProcessor {
  constructor() {
    super();
    this.chunks = [];
    this.offset = 0;
    this.queued = 0;
    this.feed = null;
    this.port.onmessage = (event) => {
      if (event.data?.port) {
        this.feed = event.data.port;
        this.feed.onmessage = (msg) => {
          const chunk = msg.data;
          if (!(chunk instanceof Float32Array) || chunk.length < 2) return;
          const frames = chunk.length >>> 1;
          this.chunks.push(chunk);
          this.queued += frames;
          while (this.queued > MAX_QUEUED_FRAMES && this.chunks.length > 1) {
            const dropped = this.chunks.shift();
            this.queued -= (dropped.length >>> 1) - this.offset;
            this.offset = 0;
          }
        };
      } else if (event.data?.type === "clear") {
        this.chunks = [];
        this.offset = 0;
        this.queued = 0;
      }
    };
  }

  process(_inputs, outputs) {
    const output = outputs[0];
    if (!output || output.length === 0) return true;
    const left = output[0];
    const right = output[1];
    for (let i = 0; i < left.length; i += 1) {
      const chunk = this.chunks[0];
      if (!chunk) {
        left[i] = 0;
        if (right) right[i] = 0;
        continue;
      }
      const base = this.offset * 2;
      left[i] = chunk[base];
      if (right) right[i] = chunk[base + 1];
      this.offset += 1;
      this.queued -= 1;
      if (this.offset * 2 >= chunk.length) {
        this.chunks.shift();
        this.offset = 0;
      }
    }
    return true;
  }
}

registerProcessor("qlie-output", QlieAudioOutput);
