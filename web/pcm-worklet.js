// Plays raw 16-bit stereo PCM from a small ring buffer, keeping only ~40 ms queued so audio stays in sync with the picture.
class PcmPlayer extends AudioWorkletProcessor {
  constructor() {
    super();
    this.cap = sampleRate;                       // one second of room
    this.buf = [new Float32Array(this.cap), new Float32Array(this.cap)];
    this.read = 0;
    this.write = 0;
    this.count = 0;
    this.primed = false;
    this.target = Math.round(sampleRate * 0.04);
    this.max = Math.round(sampleRate * 0.14);
    this.port.onmessage = e => this.push(e.data);
  }

  push(pcm) {
    const frames = pcm.length >> 1;
    for (let i = 0; i < frames; i++) {
      if (this.count === this.cap) { this.read = (this.read + 1) % this.cap; this.count--; }
      this.buf[0][this.write] = pcm[i * 2] / 32768;
      this.buf[1][this.write] = pcm[i * 2 + 1] / 32768;
      this.write = (this.write + 1) % this.cap;
      this.count++;
    }
    if (this.count > this.max) {                  // fell behind: jump forward instead of playing late
      const skip = this.count - this.target;
      this.read = (this.read + skip) % this.cap;
      this.count -= skip;
    }
  }

  process(inputs, outputs) {
    const out = outputs[0];
    const n = out[0].length;
    if (!this.primed && this.count >= this.target) this.primed = true;
    if (!this.primed || this.count < n) { this.primed = false; return true; }   // silence while (re)buffering
    for (let i = 0; i < n; i++) {
      out[0][i] = this.buf[0][this.read];
      if (out[1]) out[1][i] = this.buf[1][this.read];
      this.read = (this.read + 1) % this.cap;
    }
    this.count -= n;
    return true;
  }
}
registerProcessor('pcm-player', PcmPlayer);
