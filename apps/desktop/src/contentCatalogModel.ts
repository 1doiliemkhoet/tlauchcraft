export type CatalogKind = 'mod' | 'modpack' | 'resourcepack' | 'shader';
export type Entry = { slug: string; name: string; desc: string };
const normalized = (value: string) => value.normalize('NFD').replace(/[\u0300-\u036f]/g, '').toLowerCase().replace(/đ/g, 'd');
export function filterCatalog(entries: Entry[], query: string): Entry[] {
  const needle = normalized(query.trim());
  return entries.filter(entry => normalized(entry.slug + ' ' + entry.name + ' ' + entry.desc).includes(needle));
}
