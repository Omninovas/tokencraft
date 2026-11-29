export const legacyModel = 'fal-ai/flux/dev';
export const imageEditModel = 'fal-ai/flux-general/image-to-image';
export const imageEditSourceLimit = 2 * 1024 * 1024;
export const imagePromptByteLimit = 4_000;

const sizes = new Map([
  ['1:1', [1024, 1024]],
  ['4:3', [1024, 768]],
  ['3:4', [768, 1024]],
  ['16:9', [1024, 576]],
  ['9:16', [576, 1024]],
]);
const mediaLimit = 8 * 1024 * 1024;
const pngSignature = Buffer.from('89504e470d0a1a0a', 'hex');

function imageOptions({ prompt, count, aspect_ratio: aspect }) {
  const size = sizes.get(aspect);
  if (!size || Buffer.byteLength(prompt) > imagePromptByteLimit || !Number.isInteger(count) || count < 1 || count > 4) return;
  const [width, height] = size;
  return { prompt, image_size: { width, height }, num_images: count, output_format: 'png',
    enable_safety_checker: true };
}

function imageFiles(result) {
  const images = result?.images;
  return Array.isArray(images) && images.length <= 4 ? images.map((item) => item?.url) : [];
}

export const models = new Map([
  [legacyModel, {
    kind: 'image',
    statusPath: 'fal-ai/flux',
    mediaType: 'image/png',
    maxBytes: 2 * 1024 * 1024,
    input: imageOptions,
    files: imageFiles,
  }],
  [imageEditModel, {
    kind: 'image_edit',
    statusPath: 'fal-ai/flux-general',
    mediaType: 'image/png',
    maxBytes: imageEditSourceLimit,
    input(edit) {
      const options = imageOptions(edit);
      const encoded = edit.source_image?.data_base64;
      if (!options || edit.source_image?.media_type !== 'image/png' || typeof encoded !== 'string'
          || encoded.length > Math.ceil(imageEditSourceLimit / 3) * 4) return;
      const bytes = Buffer.from(encoded, 'base64');
      if (bytes.length > imageEditSourceLimit || bytes.toString('base64') !== encoded
          || !bytes.subarray(0, pngSignature.length).equals(pngSignature)) return;
      return { ...options, image_url: `data:image/png;base64,${encoded}` };
    },
    files: imageFiles,
  }],
  ['fal-ai/pixverse/v6/text-to-video', {
    kind: 'video',
    statusPath: 'fal-ai/pixverse',
    mediaType: 'video/mp4',
    maxBytes: mediaLimit,
    input({ prompt, duration_seconds: duration, aspect_ratio: aspect, resolution }) {
      if (duration !== 5 || aspect !== '16:9' || resolution !== '720p' || Buffer.byteLength(prompt) > 2048) return;
      return { prompt, duration, aspect_ratio: aspect, resolution, enable_safety_checker: true };
    },
    files: (result) => [result?.video?.url],
  }],
  ['fal-ai/stable-audio-25/text-to-audio', {
    kind: 'audio',
    statusPath: 'fal-ai/stable-audio-25',
    mediaType: 'audio/wav',
    mediaAliases: ['audio/x-wav', 'audio/wave'],
    maxBytes: mediaLimit,
    input({ prompt, duration_seconds: duration, format }) {
      if (![5, 10].includes(duration) || format !== 'wav' || Buffer.byteLength(prompt) > 2048) return;
      return { prompt, seconds_total: duration, enable_safety_checker: true };
    },
    // fal documents a File object and also shows a bare URL in its example.
    files: (result) => [typeof result?.audio === 'string' ? result.audio : result?.audio?.url],
  }],
  ['fal-ai/meshy/v6/text-to-3d', {
    kind: 'mesh',
    statusPath: 'fal-ai/meshy',
    mediaType: 'model/gltf-binary',
    maxBytes: mediaLimit,
    input({ prompt, format }) {
      if (format !== 'glb' || [...prompt].length > 600) return;
      return { prompt, mode: 'preview', should_remesh: true, target_polycount: 10_000, enable_safety_checker: true };
    },
    files: (result) => [result?.model_glb?.url],
  }],
]);
