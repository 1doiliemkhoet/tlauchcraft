import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { open } from '@tauri-apps/plugin-dialog';
import {
  buildJoinAddresses,
  canBackupWorld,
  canEditServerConfig,
  canRestoreBackup,
  d001Warning,
  isBlockedStopCommand,
  isDedicatedProcessState,
  mergeConsoleLogs,
  processDiagnosis,
} from './dedicatedServerState';
import {
  dedicatedServer,
  subscribeDedicatedServerEvents,
  type DedicatedHostIpv4,
  type DedicatedImportProgress,
  type DedicatedProcessState,
  type DedicatedServerBackup,
  type DedicatedServerLog,
  type DedicatedServerLogDelta,
  type DedicatedServerManifest,
  type DedicatedServerPlayer,
} from './backend';

const codeHelp: Record<string,string> = {
  INVALID_SERVER_PACK:'ZIP không phải server pack hợp lệ hoặc vượt giới hạn an toàn.',
  UNSAFE_ARCHIVE_ENTRY:'ZIP chứa đường dẫn, symlink hoặc mục giải nén không an toàn.',
  JAVA_17_NOT_FOUND:'Không tìm thấy Java 17.',
  JAVA_VERSION_MISMATCH:'Java tìm thấy không phải phiên bản 17.',
  FORGE_LAUNCHER_NOT_FOUND:'Không tìm thấy Forge server launcher trong pack.',
  BACKUP_WORLD_BUSY:'Server phải ở trạng thái Stopped mới được backup/restore.',
};
function errorCode(error: unknown) {
  const value = String(error);
  const code = value.match(/[A-Z][A-Z0-9_]{3,}:/)?.[0]?.slice(0,-1);
  return code ? `${code} — ${codeHelp[code] ?? value.slice(value.indexOf(':')+1).trim()}` : value;
}
type ConsoleHandle = {
  ready: boolean;
  afterSequence: number;
  applyDelta: (delta: DedicatedServerLogDelta) => void;
};
const DedicatedServerConsole = memo(function DedicatedServerConsole({
  serverId,
  running,
  busy,
  onSend,
  handle,
}: {
  serverId: string;
  running: boolean;
  busy: boolean;
  onSend: (value: string) => void;
  handle: ConsoleHandle;
}) {
  const [logs, setLogs] = useState<DedicatedServerLog[]>([]);
  const [command, setCommand] = useState('');
  const [following, setFollowing] = useState(true);
  const consoleRef = useRef<HTMLPreElement | null>(null);
  const autoScrollRef = useRef(true);
  const applyDelta = useCallback((delta: DedicatedServerLogDelta) => {
    const prevSeq = handle.afterSequence;
    const nextSeq = delta.reset
      ? (delta.logs.length ? delta.logs[delta.logs.length - 1].sequence : delta.next_sequence)
      : Math.max(prevSeq, delta.next_sequence, ...delta.logs.map(item => item.sequence));
    handle.afterSequence = nextSeq;
    setLogs(old => mergeConsoleLogs(old, delta, prevSeq, 400).logs);
  }, [handle]);
  useEffect(() => {
    let active = true;
    handle.ready = false;
    handle.afterSequence = 0;
    handle.applyDelta = applyDelta;
    setLogs([]);
    if (!serverId) {
      handle.ready = true;
      return () => { active = false; handle.ready = false; handle.applyDelta = () => {}; };
    }
    void dedicatedServer.logs(serverId).then(initial => {
      if (!active) return;
      const bounded = initial.slice(-400);
      setLogs(bounded);
      handle.afterSequence = bounded.length ? bounded[bounded.length - 1].sequence : 0;
      handle.ready = true;
    }).catch(() => {
      if (active) handle.ready = true;
    });
    return () => { active = false; handle.ready = false; handle.applyDelta = () => {}; };
  }, [serverId, handle, applyDelta]);
  useEffect(() => {
    const el = consoleRef.current;
    if (el && autoScrollRef.current) el.scrollTop = el.scrollHeight;
  }, [logs]);
  const renderedLogs = useMemo(
    () => (logs.length ? logs.map(log => `[${log.stream}] ${log.line}`).join('\n') : 'Chưa có log.'),
    [logs],
  );
  const send = () => {
    const value = command.trim();
    if (!value || !running || busy) return;
    onSend(value);
    setCommand('');
  };
  return <section className="panel-sub"><h3>Live Console</h3>
    <pre ref={consoleRef} className="logbox" aria-label="Dedicated server console" onScroll={e => {
      const el = e.currentTarget;
      const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
      if (autoScrollRef.current !== atBottom) {
        autoScrollRef.current = atBottom;
        setFollowing(atBottom);
      }
    }}>{renderedLogs}</pre>
    <div className="form-row"><input aria-label="Server console command" value={command} disabled={!running} onChange={e => setCommand(e.target.value)} onKeyDown={e => { if (e.key === 'Enter' && running && command.trim()) send(); }} placeholder="say hello"/>
    <button disabled={!running || busy || !command.trim()} onClick={send}>Send</button>
    {!following && <button onClick={() => { autoScrollRef.current = true; setFollowing(true); const el = consoleRef.current; if (el) el.scrollTop = el.scrollHeight; }}>Cuộn xuống cuối</button>}
    <button onClick={() => setLogs([])}>Xóa khung xem</button></div>
    <p className="muted">Giữ tối đa 400 dòng cuối; chỉ nhận delta log mới; tự cuộn dừng khi kéo lên.</p></section>;
});

export default function DedicatedServerPanel() {
  const [servers, setServers] = useState<DedicatedServerManifest[]>([]);
  const [serverId, setServerId] = useState('');
  const [status, setStatus] = useState<DedicatedProcessState>('Stopped');
  const [players, setPlayers] = useState<DedicatedServerPlayer[]>([]);
  const [backups, setBackups] = useState<DedicatedServerBackup[]>([]);
  const [details, setDetails] = useState<{ java_17_available: boolean; java_17_checked: boolean } | null>(null);
  const [hostIps, setHostIps] = useState<DedicatedHostIpv4[]>([]);
  const [archive, setArchive] = useState('');
  const [newId, setNewId] = useState('');
  const [displayName, setDisplayName] = useState('');
  const [progress, setProgress] = useState<DedicatedImportProgress | null>(null);
  const [backupName, setBackupName] = useState('backup');
  const [bind, setBind] = useState('127.0.0.1');
  const [trustedLan, setTrustedLan] = useState(false);
  const [port, setPort] = useState(25565);
  const [viewDistance, setViewDistance] = useState(8);
  const [simulationDistance, setSimulationDistance] = useState(5);
  const [onlineMode, setOnlineMode] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');
  const pollInFlightRef = useRef(false);
  const pollSequenceRef = useRef(0);
  const refreshSeqRef = useRef(0);
  const configSeqRef = useRef(0);
  const consoleHandleRef = useRef<ConsoleHandle>({ ready: false, afterSequence: 0, applyDelta: () => {} });
  const statusRef = useRef<DedicatedProcessState>(status);
  statusRef.current = status;
  const serverIdRef = useRef(serverId);
  serverIdRef.current = serverId;
  const newIdRef = useRef(newId);
  newIdRef.current = newId;

  const selected = useMemo(() => servers.find(s => s.server_id === serverId), [servers, serverId]);
  const stopped = canEditServerConfig(status);
  const running = status === 'Running';
  const busyWorld = !canBackupWorld(status);
  const joinAddresses = useMemo(
    () => buildJoinAddresses(bind, port, trustedLan, hostIps),
    [bind, port, trustedLan, hostIps],
  );
  const rfc1918Ips = useMemo(() => hostIps.filter(item => item.kind === 'lan'), [hostIps]);

  const refreshHostIps = useCallback(async () => {
    const ips = await dedicatedServer.hostIpv4();
    setHostIps(old => (JSON.stringify(old) === JSON.stringify(ips) ? old : ips));
  }, []);

  const refreshServers = useCallback(async () => {
    const values = await dedicatedServer.list();
    setServers(values);
    if (!serverIdRef.current && values.length) setServerId(values[0].server_id);
  }, []);

  const loadSelectedConfig = useCallback(async (targetId: string) => {
    if (!targetId) return;
    const token = ++configSeqRef.current;
    const cfg = await dedicatedServer.config(targetId);
    if (token !== configSeqRef.current || serverIdRef.current !== targetId) return;
    setBind(cfg.bind);
    setPort(cfg.port);
    setTrustedLan(cfg.trusted_lan);
    setViewDistance(cfg.view_distance);
    setSimulationDistance(cfg.simulation_distance);
    setOnlineMode(cfg.online_mode);
  }, []);

  const refreshSelected = useCallback(async (targetId = serverIdRef.current) => {
    if (!targetId) return;
    const token = ++refreshSeqRef.current;
    const [s, p, b, d] = await Promise.all([
      dedicatedServer.status(targetId),
      dedicatedServer.players(targetId),
      dedicatedServer.backups(targetId),
      dedicatedServer.details(targetId),
    ]);
    if (token !== refreshSeqRef.current || serverIdRef.current !== targetId) return;
    setStatus(old => (old === s.state ? old : s.state));
    setPlayers(old => (JSON.stringify(old) === JSON.stringify(p) ? old : p));
    setBackups(old => (JSON.stringify(old) === JSON.stringify(b) ? old : b));
    setDetails(old => (JSON.stringify(old) === JSON.stringify(d) ? old : d));
  }, []);

  useEffect(() => {
    void refreshServers().catch(e => setError(errorCode(e)));
    void refreshHostIps().catch(() => {});
  }, [refreshServers, refreshHostIps]);

  useEffect(() => {
    if (!serverId) return;
    void refreshSelected(serverId).catch(e => setError(errorCode(e)));
    void loadSelectedConfig(serverId).catch(e => setError(errorCode(e)));
  }, [serverId, refreshSelected, loadSelectedConfig]);

  useEffect(() => {
    if (!serverId) return;
    const sequence = ++pollSequenceRef.current;
    let disposed = false;
    let timer: number | undefined;
    let tickCount = 0;
    const current = () => !disposed && pollSequenceRef.current === sequence;
    const delayFor = (state: DedicatedProcessState) => (state === 'Running' ? 2500 : state === 'Stopped' ? 10000 : 5000);
    const schedule = (delay: number) => {
      if (current() && !document.hidden && timer === undefined) {
        timer = window.setTimeout(() => { timer = undefined; void poll(); }, delay);
      }
    };
    const poll = async () => {
      if (!current() || document.hidden) return;
      if (pollInFlightRef.current) { schedule(150); return; }
      pollInFlightRef.current = true;
      let nextDelay = delayFor(statusRef.current);
      try {
        const previousState = statusRef.current;
        const next = await dedicatedServer.status(serverId);
        nextDelay = delayFor(next.state);
        const ch = consoleHandleRef.current;
        const delta = ch.ready ? await dedicatedServer.logsSince(serverId, ch.afterSequence) : null;
        const stateChanged = previousState !== next.state;
        tickCount += 1;
        // Avoid walking/hashing backup manifests on disk every 2.5s while the server is running.
        const refreshMetadata = stateChanged || (next.state === 'Stopped' && tickCount % 2 === 0);
        const refreshPlayersOnly = !refreshMetadata && next.state === 'Running' && tickCount % 4 === 0;
        const [playersNow, backupsNow, detailsNow] = refreshMetadata
          ? await Promise.all([
            dedicatedServer.players(serverId),
            dedicatedServer.backups(serverId),
            dedicatedServer.details(serverId),
          ])
          : refreshPlayersOnly
            ? [await dedicatedServer.players(serverId), null, null]
            : [null, null, null];
        if (current() && !document.hidden) {
          setStatus(old => (old === next.state ? old : next.state));
          if (playersNow) setPlayers(old => (JSON.stringify(old) === JSON.stringify(playersNow) ? old : playersNow));
          if (backupsNow) setBackups(old => (JSON.stringify(old) === JSON.stringify(backupsNow) ? old : backupsNow));
          if (detailsNow) setDetails(old => (JSON.stringify(old) === JSON.stringify(detailsNow) ? old : detailsNow));
          if (delta) ch.applyDelta(delta);
        }
      } catch (e) {
        if (current() && !document.hidden) setError(errorCode(e));
      } finally {
        pollInFlightRef.current = false;
        if (current() && !document.hidden) schedule(nextDelay);
      }
    };
    const onVisibility = () => {
      if (document.hidden) {
        if (timer !== undefined) window.clearTimeout(timer);
        timer = undefined;
      } else if (current() && timer === undefined) {
        schedule(0);
      }
    };
    document.addEventListener('visibilitychange', onVisibility);
    schedule(2500);
    return () => {
      disposed = true;
      if (pollSequenceRef.current === sequence) pollSequenceRef.current++;
      if (timer !== undefined) window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', onVisibility);
    };
  }, [serverId]);

  useEffect(() => {
    let unsubscribe: (() => void) | undefined;
    let active = true;
    void subscribeDedicatedServerEvents((name, payload: any) => {
      if (!active) return;
      if (name === 'server:import-progress') {
        if (payload?.server_id === newIdRef.current.trim()) setProgress(payload);
        return;
      }
      if (payload?.server_id !== serverIdRef.current) return;
      if (name === 'server:state-changed') {
        const next = payload.to ?? payload.state;
        if (isDedicatedProcessState(next)) setStatus(next);
      } else if (name === 'server:log') {
        // Console reads incremental sequence-based log deltas.
      } else if (name === 'server:startup-ready') {
        setStatus('Running'); setMessage('Server đã báo startup-ready.');
      } else if (name === 'server:crashed') setStatus('Crashed');
      else if (name === 'server:oom') {
        setStatus('OomDetected');
        setMessage('Phát hiện Java OutOfMemoryError. Kiểm tra giới hạn RAM Java 17 và log.');
      } else if (name === 'server:player-joined') {
        setMessage(`${payload.username} joined`);
        if (serverIdRef.current) void dedicatedServer.players(serverIdRef.current).then(setPlayers).catch(() => {});
      } else if (name === 'server:player-left') {
        setMessage(`${payload.username} left`);
        if (serverIdRef.current) void dedicatedServer.players(serverIdRef.current).then(setPlayers).catch(() => {});
      } else if (name === 'server:backup-completed') setMessage('Backup hoàn tất.');
    }).then(fn => {
      if (!active) fn();
      else unsubscribe = fn;
    }).catch(e => {
      if (active) setError(errorCode(e));
    });
    return () => { active = false; unsubscribe?.(); };
  }, []);

  const run = useCallback(async (action: () => Promise<unknown>) => {
    setBusy(true); setError(''); setMessage('');
    try {
      await action();
      const activeId = serverIdRef.current;
      if (activeId) await refreshSelected(activeId);
      await refreshServers();
    } catch (e) {
      setError(errorCode(e));
    } finally {
      setBusy(false);
    }
  }, [refreshSelected, refreshServers]);

  const sendConsoleCommand = useCallback((value: string) => run(async () => {
    if (isBlockedStopCommand(value)) {
      throw new Error('STOP_COMMAND_RESERVED: dùng nút Graceful Stop để gọi stop_gracefully(), không gửi lệnh stop trong console.');
    }
    await dedicatedServer.command(serverIdRef.current, value);
  }), [run]);

  const chooseZip = async () => {
    const value = await open({ multiple: false, filters: [{ name: 'Minecraft Server Pack', extensions: ['zip'] }] });
    if (typeof value === 'string') setArchive(value);
  };
  const importPack = () => run(async () => {
    if (!archive || !newId.trim() || !displayName.trim()) throw new Error('Nhập ZIP, server ID và tên server.');
    const result = await dedicatedServer.importPack(archive, newId.trim(), displayName.trim());
    setServerId(result.manifest.server_id);
    setProgress(null);
    setMessage('Import server pack hoàn tất.');
  });
  const saveConfig = () => run(async () => {
    await dedicatedServer.updateConfig(serverId, { bind, port, trustedLan, viewDistance, simulationDistance, onlineMode });
    await loadSelectedConfig(serverId);
    setMessage('Đã lưu cấu hình server.properties.');
  });
  const copyAddress = (address: string) => {
    void navigator.clipboard.writeText(address)
      .then(() => setMessage(`Đã copy địa chỉ ${address}.`))
      .catch(() => setError('Không thể truy cập clipboard; hãy copy địa chỉ thủ công.'));
  };
  const createBackup = () => run(() => dedicatedServer.createBackup(serverId, backupName));
  const restore = (backup: DedicatedServerBackup) => run(async () => {
    if (backup.status !== 'valid') throw new Error('BACKUP_MANIFEST_INVALID: backup manifest không hợp lệ.');
    if (!window.confirm('Restore backup? World hiện tại sẽ được giữ lại ở thư mục world.pre-restore-*; thao tác không xóa world cũ.')) return;
    const result = await dedicatedServer.restoreBackup(serverId, backup.backup_id);
    setMessage(`Restore xong. World cũ được giữ tại: ${result.preserved_world ?? '(không có world cũ)'}`);
  });

  return <section className="panel dedicated-server-panel">
    <div className="section-head"><div><h2>Dedicated Server (Self-Hosted)</h2><p className="muted">Server độc lập; dữ liệu và vòng đời không dùng chung Client Instances.</p></div><button onClick={() => void run(async () => { await refreshServers(); await refreshHostIps(); })}>Refresh</button></div>
    {error && <div className="notice" role="alert"><strong>{error}</strong></div>}
    {message && <div className="item" role="status">{message}</div>}
    <section className="panel-sub">
      <h3>Import Server Pack ZIP</h3>
      <div className="form-row"><input aria-label="Server pack ZIP" value={archive} readOnly placeholder="Chọn file server pack .zip"/><button onClick={() => void chooseZip()}>Browse ZIP</button></div>
      <div className="form-row"><label className="field-label">Server ID<input value={newId} onChange={e => setNewId(e.target.value)} placeholder="my-forge-server" maxLength={64}/></label><label className="field-label">Display name<input value={displayName} onChange={e => setDisplayName(e.target.value)} placeholder="My Forge Server" maxLength={128}/></label></div>
      <button className="primary" disabled={busy || !archive || !newId.trim() || !displayName.trim()} onClick={() => void importPack()}>Import server pack</button>
      {progress && <div><p>{progress.stage}: {progress.entries_processed}/{progress.total_entries} entries · {progress.bytes_extracted.toLocaleString()} bytes</p><progress max={progress.total_entries || 1} value={progress.total_entries ? progress.entries_processed : 0}/></div>}
      <p className="muted">Lỗi import hiển thị mã gốc: INVALID_SERVER_PACK, UNSAFE_ARCHIVE_ENTRY, JAVA_17_NOT_FOUND, JAVA_VERSION_MISMATCH, FORGE_LAUNCHER_NOT_FOUND.</p>
    </section>
    <section className="panel-sub">
      <h3>Server instance</h3>
      <div className="form-row"><select aria-label="Dedicated server" value={serverId} onChange={e => setServerId(e.target.value)}><option value="">Chọn dedicated server</option>{servers.map(s => <option key={s.server_id} value={s.server_id}>{s.display_name} · {s.server_id}</option>)}</select>
        <span className={`chip state-${status.toLowerCase()}`}>{status}</span></div>
      {selected && <div className="item"><strong>{selected.display_name}</strong><span>Minecraft {selected.minecraft_version} · {selected.loader}</span><span>Java 17: {details?.java_17_checked ? (details.java_17_available ? 'available' : 'not found') : 'not checked'}</span><button disabled={busy} onClick={() => void run(async () => { const available = await dedicatedServer.discoverJava17(); setDetails(old => (old ? { ...old, java_17_available: available, java_17_checked: true } : old)); })}>Kiểm tra Java 17</button></div>}
      <div className="form-row">
        <button className="primary" disabled={!serverId || busy || !stopped} onClick={() => void run(() => dedicatedServer.start(serverId))}>Start</button>
        <button disabled={!serverId || busy || !(running || status === 'Starting')} onClick={() => void run(() => dedicatedServer.stop(serverId))}>Graceful Stop</button>
        <button disabled={!serverId || busy || !(status === 'Crashed' || status === 'OomDetected')} onClick={() => void run(() => dedicatedServer.resetCrash(serverId))}>Reset crash state</button>
      </div>
      {processDiagnosis(status) && <div className="notice">{processDiagnosis(status)}</div>}
    </section>
    <section className="panel-sub">
      <h3>Network &amp; server.properties</h3>
      <p className="muted">Local only mặc định bind <code>127.0.0.1</code>. Bật Trusted LAN để bind <code>0.0.0.0</code> (nghe cả mạng LAN lẫn Radmin VPN <code>26.x.x.x</code>) hoặc chọn một IPv4 RFC1918 cụ thể.</p>
      <div className="form-row">
        <label><input type="checkbox" checked={trustedLan} disabled={!stopped} onChange={e => { const enabled = e.target.checked; setTrustedLan(enabled); setBind(enabled ? '0.0.0.0' : '127.0.0.1'); }}/> Trusted LAN / Radmin VPN (opt-in)</label>
        <label>Bind IPv4<input aria-label="Bind IPv4" value={bind} disabled={!stopped} onChange={e => setBind(e.target.value)}/></label>
        <label>Port<input aria-label="Server port" type="number" min={1} max={65535} value={port} disabled={!stopped} onChange={e => setPort(Number(e.target.value))}/></label>
      </div>
      {trustedLan && stopped && <div className="form-row">
        <button type="button" onClick={() => setBind('0.0.0.0')}>Bind 0.0.0.0 (LAN + Radmin VPN)</button>
        {rfc1918Ips.map(item => <button type="button" key={item.ip} onClick={() => setBind(item.ip)}>Chỉ bind {item.ip}</button>)}
      </div>}
      <div className="form-row">
        <label>View distance<input type="number" min={1} max={32} value={viewDistance} disabled={!stopped} onChange={e => setViewDistance(Number(e.target.value))}/></label>
        <label>Simulation distance<input type="number" min={1} max={32} value={simulationDistance} disabled={!stopped} onChange={e => setSimulationDistance(Number(e.target.value))}/></label>
        <label><input type="checkbox" checked={onlineMode} disabled={!stopped} onChange={e => setOnlineMode(e.target.checked)}/> online-mode (tắt cho non-pre)</label>
      </div>
      <div className="join-addresses" aria-label="Địa chỉ kết nối máy chủ">
        <div className="join-addresses-head">
          <strong>Địa chỉ cho bạn bè kết nối</strong>
          <button type="button" disabled={busy} onClick={() => void refreshHostIps().catch(e => setError(errorCode(e)))}>Làm mới IP</button>
        </div>
        {joinAddresses.map(entry => <div className="join-address-row" key={`${entry.label}-${entry.address}`}>
          <span>{entry.label}</span>
          <code className="mono">{entry.address}</code>
          <button type="button" className="copy-btn" onClick={() => copyAddress(entry.address)}>Copy</button>
        </div>)}
        {trustedLan && bind === '0.0.0.0' && hostIps.length === 0 && <p className="muted">Chưa phát hiện IPv4 LAN/Radmin nào đang hoạt động. Mở Radmin VPN hoặc kiểm tra card mạng rồi bấm &quot;Làm mới IP&quot;.</p>}
      </div>
      {d001Warning(trustedLan, onlineMode) && <div className="notice">{d001Warning(trustedLan, onlineMode)}</div>}
      <button disabled={!serverId || busy || !stopped} onClick={() => void saveConfig()}>Save config</button>
      {!stopped && <p className="muted">Khóa chỉnh sửa cấu hình khi server không ở trạng thái Stopped.</p>}
    </section>
    <DedicatedServerConsole serverId={serverId} running={running} busy={busy} onSend={sendConsoleCommand} handle={consoleHandleRef.current}/>
    <section className="panel-sub">
      <h3>Players</h3>
      {players.length ? players.map(player => <div className="item" key={player.uuid}><strong>{player.username ?? '(username unavailable)'}</strong><span className="mono">{player.uuid}</span></div>) : <p className="muted">Không có metadata player hoặc server chưa ghi nhận người chơi.</p>}
    </section>
    <section className="panel-sub">
      <h3>Backups</h3>
      <div className="form-row"><input aria-label="Backup name" value={backupName} onChange={e => setBackupName(e.target.value)} disabled={!stopped} maxLength={80}/><button disabled={!serverId || busy || busyWorld} onClick={() => void createBackup()}>Create backup</button></div>
      {busyWorld && <p className="muted">BACKUP_WORLD_BUSY — Backup và Restore chỉ khả dụng khi Stopped.</p>}
      {backups.map(backup => <div className="item" key={backup.backup_id}><strong>{backup.backup_id}</strong><span>{backup.files_count} files · {backup.total_bytes.toLocaleString()} bytes</span><span>Manifest: {backup.status}</span>
        <button disabled={!canRestoreBackup(status, backup.status) || busy} onClick={() => void restore(backup)}>Restore</button>
        {backup.status !== 'valid' && <small>Restore bị khóa: backup manifest hỏng/thiếu hoặc đường dẫn không an toàn.</small>}
      </div>)}
      <p className="muted">Restore giữ nguyên world hiện tại bằng cách chuyển nó sang world.pre-restore-*; không xóa world cũ.</p>
    </section>
  </section>;
}
