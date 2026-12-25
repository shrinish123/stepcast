// Just enough of createImageBitmap and OffscreenCanvas for screenshots.js.
// A captured "JPEG" here is the JPEG magic and one more byte: every pixel of
// the picture has that grey level, so tests choose which captures look alike.

const MAGIC = {
  'image/webp': [0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50],
  'image/jpeg': [0xff, 0xd8, 0xff],
  'image/png': [0x89, 0x50, 0x4e, 0x47],
};

/**
 * A capture, base64, whose every pixel has grey level `level`. Captures of
 * one level with different `salt`s differ byte for byte but look the same,
 * as two JPEGs of one picture can.
 */
export function capture(level, salt = null) {
  return Buffer.from(salt === null ? [0xff, 0xd8, 0xff, level] : [0xff, 0xd8, 0xff, salt, level]).toString('base64');
}

/**
 * Installs the fakes. With `webp: false`, convertToBlob makes a PNG when
 * asked for WebP, as a browser that cannot encode WebP does. `gate(level)`,
 * when given, is awaited before a capture of that level is decoded, and
 * `encodeGate(level)` before a picture of that level is encoded.
 * @returns {{encoded: {type: string, width: number, height: number}[], decoded: number[], uninstall: () => void}}
 *   `decoded` holds the level of each capture decoded
 */
export function installFakeCanvas({ webp = true, width = 2880, height = 1640, gate = null, encodeGate = null } = {}) {
  const encoded = [];
  const decoded = [];
  globalThis.createImageBitmap = async (blob) => {
    const bytes = new Uint8Array(await blob.arrayBuffer());
    const level = bytes[bytes.length - 1];
    decoded.push(level);
    if (gate) await gate(level);
    return { width, height, level, close() {} };
  };
  globalThis.OffscreenCanvas = class {
    constructor(w, h) {
      this.width = w;
      this.height = h;
      this.level = 0;
    }

    getContext() {
      return {
        drawImage: (bitmap) => {
          this.level = bitmap.level;
        },
        getImageData: (_x, _y, w, h) => ({ data: new Uint8ClampedArray(w * h * 4).fill(this.level) }),
      };
    }

    async convertToBlob({ type }) {
      if (encodeGate) await encodeGate(this.level);
      const made = type === 'image/webp' && !webp ? 'image/png' : type;
      encoded.push({ type: made, width: this.width, height: this.height });
      return new Blob([new Uint8Array([...MAGIC[made], this.level])], { type: made });
    }
  };
  return {
    encoded,
    decoded,
    uninstall() {
      delete globalThis.createImageBitmap;
      delete globalThis.OffscreenCanvas;
    },
  };
}
