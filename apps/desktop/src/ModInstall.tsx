import { useState } from 'react';
import { open } from '@tauri-apps/plugin-dialog';
import { backendError } from './desktopState';
import {
  operations, type Capabilities, type ModInstallResult,
  type ModPlan, type ModVersion, type OfflineProfile
} from './backend';

export default function ModInstall({
  caps, profiles, minecraft, projectId, title, onBusy, onInstalled
}: {
  caps: Capabilities;
  profiles: OfflineProfile[];
  minecraft: string;
  projectId: string;
  title: string;
  onBusy: (busy: boolean) => void;
  onInstalled: (result: ModInstallResult) => Promise<void>;
}) {
  const forgeVersions = minecraft === '1.20.1' ? ['47.4.0'] : ['36.2.29', '36.2.34', '36.2.42'];
  const [forge, setForge] = useState(forgeVersions[0]);
  const [versions, setVersions] = useState<ModVersion[] | null>(null);
  const [versionId, setVersionId] = useState('');
  const [plan, setPlan] = useState<ModPlan | null>(null);
  const [profileId, setProfileId] = useState('');
  const [javaPath, setJavaPath] = useState('');
  const [name, setName] = useState(title.slice(0, 60));
  const [consent, setConsent] = useState(false);
  const [status, setStatus] = useState('');
  const [error, setError] = useState('');
  const selection = { minecraft, forge };

  async function run(label: string, action: () => Promise<void>) {
    setStatus(label);
    onBusy(true);
    setError('');
    try { await action(); }
    catch (e) { setError(backendError(e)); }
    finally { setStatus(''); onBusy(false); }
  }

  return <section className="panel" aria-label="One-click Mod Manager">
    <h3>Cài {title} vào instance Forge mới</h3>
    <p>Minecraft {minecraft}. Modrinth khai báo theo họ Forge. Khả năng chạy với bản Forge đã chọn cần được kiểm tra khi chơi.</p>
    <fieldset disabled={!!status}>
      <div className="form-row">
        <label>Bản Forge <select value={forge} onChange={e => {
          setForge(e.target.value);
          setVersions(null);
          setVersionId('');
          setPlan(null);
          setConsent(false);
          setError('');
        }}>
          {forgeVersions.map(version => <option key={version}>{version}</option>)}
        </select></label>
        <button onClick={() => void run('Đang lấy các bản mod…', async () => {
          setPlan(null);
          setConsent(false);
          setVersionId('');
          setVersions(await operations.modVersions(caps, selection, projectId));
        })}>Tìm bản mod</button>
        {versions && <label>Bản mod <select value={versionId} onChange={e => {
          setVersionId(e.target.value);
          setPlan(null);
          setConsent(false);
          setError('');
        }}>
          <option value="">Chọn bản mod</option>
          {versions.map(version => <option key={version.id} value={version.id}>
            {version.version_number} ({version.version_type}, {version.id})
          </option>)}
        </select></label>}
        <button disabled={!versionId} onClick={() => void run('Đang kiểm tra dependency…', async () => {
          setPlan(null);
          setConsent(false);
          setPlan(await operations.modPlan(caps, selection, projectId, versionId));
        })}>Xem kế hoạch cài</button>
      </div>
      {versions?.length === 0 && <p role="status">Không tìm thấy bản mod cho Minecraft và loader đã chọn.</p>}
      {plan && <>
        <h4>Tệp sẽ cài cho Minecraft {plan.plan.selection.minecraft} · Forge {plan.plan.selection.forge}</h4>
        <ul>{plan.plan.mods.map(mod => <li key={mod.version_id}>
          {mod.file.filename} · {mod.version_number} ({mod.version_type}, {mod.version_id}) · {mod.file.size.toLocaleString()} byte
        </li>)}</ul>
        <p>{plan.plan.mods.length - 1} dependency bắt buộc đã được chọn. Không phát hiện xung đột trong metadata Modrinth của kế hoạch.</p>
        <div className="form-row">
          <label>Tên instance <input value={name} maxLength={60} onChange={e => setName(e.target.value)}/></label>
          <label>Tài khoản Offline <select value={profileId} onChange={e => setProfileId(e.target.value)}>
            <option value="">Chọn tài khoản</option>
            {profiles.map(profile => <option key={profile.id} value={profile.id}>{profile.username}</option>)}
          </select></label>
        </div>
        <div className="form-row">
          <button onClick={() => setJavaPath('')}>Tự động chọn Java</button>
          <button onClick={() => void run('Đang chọn Java…', async () => {
            const path = await open({ multiple: false, filters: [{ name: 'Java executable', extensions: ['exe'] }] });
            if (typeof path === 'string') setJavaPath(path);
          })}>Chọn Java thủ công</button>
          {javaPath && <span className="mono">{javaPath}</span>}
        </div>
        <label><input type="checkbox" checked={consent} onChange={e => setConsent(e.target.checked)}/>
          Tôi đồng ý chạy trình cài Forge chính thức trên Windows. Các mod sẽ chạy bằng quyền của tài khoản này khi bấm Play.
        </label>
        <button className="primary" disabled={!consent || !profileId || !name.trim()} onClick={() => void run(
          'Đang tải, xác minh và cài Forge…', async () => {
            const result = await operations.modInstall(caps, {
              planId: plan.id, displayName: name.trim(), profileId, javaPath, hostExecutionConsent: consent
            }).finally(() => { setPlan(null); setConsent(false); });
            await onInstalled(result);
          }
        )}>Cài vào instance mới</button>
      </>}
    </fieldset>
    {status && <p role="status">{status}</p>}
    {error && <p role="alert">{error}</p>}
  </section>;
}
