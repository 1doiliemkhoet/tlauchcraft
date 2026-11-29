import { useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import mods from './vn-catalog/famous_mods.json';
import packs from './vn-catalog/famous_packs.json';
import shaders from './vn-catalog/famous_shaders.json';
import { filterCatalog, type CatalogKind } from './contentCatalogModel';

type Hit = { project_id: string; slug: string; title: string; description: string; author: string; downloads: number };
const catalogs = { mod: mods, resourcepack: packs, shader: shaders, modpack: [] };
export default function ContentCatalog() {
  const [kind, setKind] = useState<CatalogKind>('mod');
  const [query, setQuery] = useState('');
  const [version, setVersion] = useState('1.20.1');
  const [loader, setLoader] = useState('forge');
  const [hits, setHits] = useState<Hit[] | null>(null);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(false);
  const reset = () => { setHits(null); setError(''); };
  const search = async () => {
    setLoading(true); reset();
    try { setHits(await invoke<Hit[]>('modrinth_search', { kind, query, version: version.trim(), loader })); }
    catch (e) { setError(String(e)); }
    finally { setLoading(false); }
  };
  const candidates = filterCatalog(catalogs[kind], query);
  return <div className="panel">
    <h3>Khám phá nội dung Modrinth</h3>
    <p className="muted">Gợi ý offline từ VN Launcher (MIT). Chưa xác minh tương thích. Tìm online theo phiên bản và loader; không cài hay sửa instance.</p>
    <div className="form-row">
      <select aria-label="Loại nội dung" value={kind} disabled={loading} onChange={e => { setKind(e.target.value as CatalogKind); reset(); }}>
        <option value="mod">Mods</option><option value="modpack">Modpacks</option><option value="resourcepack">Resource packs</option><option value="shader">Shaders</option>
      </select>
      <input aria-label="Từ khóa" value={query} maxLength={128} disabled={loading} onChange={e => { setQuery(e.target.value); reset(); }} placeholder="Sodium, JEI..."/>
      <input aria-label="Phiên bản Minecraft" value={version} maxLength={64} disabled={loading} onChange={e => { setVersion(e.target.value); reset(); }}/>
      <select aria-label="Mod loader" value={loader} disabled={loading} onChange={e => { setLoader(e.target.value); reset(); }}>
        {['forge', 'fabric', 'neoforge', 'quilt', 'vanilla'].map(l => <option key={l}>{l}</option>)}
      </select>
      <button className="primary" disabled={loading || !version.trim() || (loader === 'vanilla' && (kind === 'mod' || kind === 'modpack'))} onClick={() => void search()}>{loading ? 'Đang tìm...' : 'Tìm Modrinth'}</button>
    </div>
    {error && <p role="alert">{error}</p>}
    {hits !== null ? <><p role="status">{hits.length} kết quả online (chưa kiểm tra dependency)</p>{hits.map(hit => <div className="item" key={hit.project_id}><div><strong>{hit.title}</strong><p>{hit.description}</p><small>{hit.author} · {hit.downloads.toLocaleString()} lượt tải · {hit.slug}</small></div></div>)}</> :
      <><p>{candidates.length} gợi ý offline (chưa xác minh phiên bản)</p>{candidates.map((entry, i) => <div className="item" key={entry.slug + i}><div><strong>{entry.name}</strong><p>{entry.desc}</p></div><button disabled={loading} onClick={() => { setQuery(entry.slug); reset(); }}>Chọn từ khóa</button></div>)}</>}
  </div>;
}
