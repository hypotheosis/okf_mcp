// What the concept screen shows of a concept's attachments, apart from the
// DOM: which files may be drawn inline, where a file is fetched from, and a
// size for display. Imports only the path helpers, so Node tests it
// (tests/read_worker/attachments.test.mjs).
import { encPath, enc } from './api.js';

// The media types the reader draws in an <img>: raster images a browser
// decodes without running anything. Never SVG (it can carry script and
// external references), and nothing is matched by prefix or by extension:
// a type is shown inline only when it is exactly one of these.
export const INLINE_IMAGE_TYPES = Object.freeze(['image/png', 'image/jpeg', 'image/gif', 'image/webp']);

// Whether a file of media type `mediaType` is drawn inline. Parameters
// (`; charset=...`), case and surrounding space are ignored.
export function isInlineImage(mediaType) {
    const bare = String(mediaType ?? '').split(';')[0].trim().toLowerCase();
    return INLINE_IMAGE_TYPES.includes(bare);
}

// The reader's route to one attachment's bytes (`path` is the API's
// '/a.files/pic.png'). The server answers it with a redirect to a
// short-lived link, so the page never holds a token, and checks the
// signed-in user's read access on every request.
export function attachmentHref(catalog, path) {
    return `/api/v1/catalogs/${enc(catalog)}/attachments/${encPath(path)}`;
}

// A byte count for display ('512 B', '1.5 KiB', '3.0 MiB').
export function fileSize(bytes) {
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let value = Number.isFinite(bytes) && bytes > 0 ? bytes : 0;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
        value /= 1024;
        unit += 1;
    }
    return unit === 0 ? `${value} B` : `${value.toFixed(1)} ${units[unit]}`;
}

// The list the screen draws from the concept's `attachments`: one entry per
// file with its display name, link, size text, media type, whether it was
// purged, and whether it is drawn inline. A purged file has no link and is
// never drawn, whatever its type.
export function attachmentEntries(catalog, attachments) {
    if (!Array.isArray(attachments)) return [];
    return attachments
        .filter(file => file && typeof file.path === 'string')
        .map(file => {
            const purged = file.purged === true;
            const mediaType = typeof file.media_type === 'string' ? file.media_type : 'application/octet-stream';
            return {
                name: file.path.split('/').filter(Boolean).pop() ?? file.path,
                href: purged ? null : attachmentHref(catalog, file.path),
                size: fileSize(file.size),
                mediaType,
                purged,
                inline: !purged && isInlineImage(mediaType),
            };
        });
}
