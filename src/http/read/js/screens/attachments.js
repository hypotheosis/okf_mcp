// A concept's "Attachments" section: one row per file (name, type and size,
// and a download link), the raster images drawn below the rows, and a purged
// file marked as removed. Every name reaches the page as a text node or an
// attribute value through h(), never as markup. The bytes are never fetched
// by the page: links and images point at the attachment route, which
// redirects to the download link (a `Content-Disposition: attachment`
// answer with `nosniff` and a CSP that allows nothing), so a file's content
// is never rendered in this origin.
import { h } from '/ui/js/core/dom.js';
import { attachmentEntries } from '../attachments.js';
import { icon } from '../icons.js';
import { pill, sectionHead } from '../parts.js';

// The note that takes an image's place when the bucket's address is not one
// this page may load from, or the file is gone.
const UNAVAILABLE = 'This image cannot be shown here. Use its download link.';

// An image that falls back to a note when it fails to load. Listeners are
// attached with addEventListener (h's `on...` attributes), as the page's CSP
// refuses inline handlers.
function figure(file) {
    const image = h('img', {
        src: file.href, alt: file.name, loading: 'lazy', class: 'attachment-image',
        onerror: () => {
            const note = h('p', { class: 'hint' }, UNAVAILABLE);
            image.replaceWith(note);
        },
    });
    return h('figure', { class: 'attachment' }, image, h('figcaption', {}, file.name));
}

// One file's row, built here because parts.js's row() takes no link
// attributes. A file with a link opens it in a new tab (the answer is a
// download, so the reader stays where it is); a purged file has none, only a
// mark saying what became of it.
function entry(file) {
    const tile = h('span', { class: 'ic' }, icon('doc'));
    const text = h('span', { class: 'tx' },
        h('span', { class: 't' }, file.name),
        h('span', { class: 's' }, `${file.mediaType} \u00b7 ${file.size}`));
    if (file.purged) {
        return h('div', { class: 'row deleted', 'data-purged': 'true' }, tile, text, pill('removed', 'deleted'));
    }
    return h('a', { class: 'row', href: file.href, target: '_blank', rel: 'noopener' },
        tile, text, h('span', { class: 'r' }, 'Download'));
}

// The section for `attachments` (the concept's list), or null without any.
export function attachmentsSection(catalog, attachments) {
    const files = attachmentEntries(catalog, attachments);
    if (!files.length) return null;
    const rows = files.map(entry);
    const images = files.filter(file => file.inline).map(figure);
    return [
        sectionHead('Attachments', { count: files.length, id: 'attachments-head' }),
        h('div', { class: 'rows', id: 'attachments' }, rows),
        images.length ? h('div', { class: 'attachment-images', id: 'attachment-images' }, images) : null,
    ];
}
