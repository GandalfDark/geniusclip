/** Which codecs the built-in player (WebView2) can decode on this PC. HEVC
 *  and AV1 need Windows extensions (the Microsoft Store's "HEVC Video
 *  Extensions" and "AV1 Video Extension"), which many PCs lack. */
export async function detectPlayback(): Promise<{ hevc: boolean; av1: boolean }> {
  const test = async (codecs: string) => {
    const contentType = `video/mp4; codecs="${codecs}"`;
    try {
      const r = await navigator.mediaCapabilities.decodingInfo({
        type: 'file',
        video: { contentType, width: 1920, height: 1080, bitrate: 20_000_000, framerate: 60 },
      });
      return r.supported;
    } catch {
      return document.createElement('video').canPlayType(contentType) !== '';
    }
  };
  // HEVC Main at level 5, AV1 Main 8-bit at level 4.0: what the app records.
  const [hevc, av1] = await Promise.all([test('hvc1.1.6.L150.B0'), test('av01.0.08M.08')]);
  return { hevc, av1 };
}
