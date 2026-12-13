// Calculate the SSIMULACRA2 score in a worker.
// Draw the original at the output dimensions when the images differ in size
// so both images share the same pixel grid.

import { ssimulacra2 } from './ssimulacra2.js';

function pixels(bitmap, w, h) {
  const canvas = new OffscreenCanvas(w, h);
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  ctx.imageSmoothingQuality = 'high';
  ctx.drawImage(bitmap, 0, 0, w, h);
  return ctx.getImageData(0, 0, w, h).data;
}

self.onmessage = (e) => {
  const { id, original, output } = e.data;
  try {
    const w = output.width;
    const h = output.height;
    const score = ssimulacra2(pixels(original, w, h), pixels(output, w, h), w, h);
    self.postMessage({ id, score });
  } catch (err) {
    self.postMessage({ id, error: String(err?.message || err) });
  } finally {
    original.close?.();
    output.close?.();
  }
};
