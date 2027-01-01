// SPDX-License-Identifier: MPL-2.0
// Retrom CrySirror WebAudio bridge (48 kHz stereo AudioWorklet + GainNode).

export async function openAudio(workletURL) {
  let context;
  try {
    context = new AudioContext({ sampleRate: 48000 });
  } catch {
    context = new AudioContext();
  }
  const gain = context.createGain();
  try {
    await context.audioWorklet.addModule(workletURL);
    const node = new AudioWorkletNode(context, "crysirror-output", {
      outputChannelCount: [2],
      processorOptions: {
        inputSampleRate: 48000,
      },
    });
    node.connect(gain);
    gain.connect(context.destination);
    const channel = new MessageChannel();
    node.port.postMessage({ port: channel.port1 }, [channel.port1]);
    return {
      port: channel.port2,
      sampleRate: context.sampleRate,
      clear: () => {
        try {
          node.port.postMessage({ type: "clear" });
        } catch {}
      },
      resume: () => context.resume().catch(() => {}),
      pause: () => context.suspend().catch(() => {}),
      volume: (value) => {
        gain.gain.value = Number.isFinite(value) ? Math.max(0, Math.min(1, value)) : 1;
      },
      close: async () => {
        try {
          node.disconnect();
          gain.disconnect();
          channel.port2.close();
        } catch {}
        await context.close().catch(() => {});
      },
    };
  } catch (error) {
    await context.close().catch(() => {});
    throw error;
  }
}
