import { describe, expect, it } from 'vitest';
import { filterCatalog } from './contentCatalogModel';
const entries = [{ slug: 'sodium', name: 'Sodium', desc: 'Tăng hiệu năng đồ họa' }, { slug: 'iris', name: 'Iris', desc: 'Shader' }];
describe('offline content catalog', () => {
  it('finds Vietnamese text without accents', () => expect(filterCatalog(entries, 'do hoa')).toEqual([entries[0]]));
  it('matches slug ignoring case', () => expect(filterCatalog(entries, 'IRIS')).toEqual([entries[1]]));
  it('preserves empty search and empty results', () => {
    expect(filterCatalog(entries, ' ')).toEqual(entries);
    expect(filterCatalog(entries, 'missing')).toEqual([]);
  });
});
