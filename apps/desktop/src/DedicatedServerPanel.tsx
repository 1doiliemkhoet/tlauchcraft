import { useCallback, useEffect, useMemo, useState } from 'react';
import { open } from '@tauri-apps/plugin-dialog';
import { dedicatedServer, subscribeDedicatedServerEvents, type DedicatedProcessState, type DedicatedServerManifest, type DedicatedServerBackup, type DedicatedServerPlayer, type DedicatedServerLog, type DedicatedImportProgress } from './backend';

const states: DedicatedProcessState[] = ['Stopped','Starting','Running','Stopping','Crashed','OomDetected'];
const codeHelp: Record<string,string> = {
  INVALID_SERVER_PACK:'ZIP không phải server pack hợp lệ hoặc vượt giới hạn an toàn.',
  UNSAFE_ARCHIVE_ENTRY:'ZIP chứa đường dẫn, symlink hoặc mục giải nén không an toàn.',
  JAVA_17_NOT_FOUND:'Không tìm thấy Java 17.',
  JAVA_VERSION_MISMATCH:'Java tìm thấy không phải phiên bản 17.',
  FORGE_LAUNCHER_NOT_FOUND:'Không tìm thấy Forge server launcher trong pack.',
  BACKUP_WORLD_BUSY:'Server phải ở trạng thái Stopped mới được backup/restore.',
  FORGE_LAUNCHER_NOT_FOUND:'Không tìm thấy Forge launcher tương thích.'
};
function errorCode(error: unknown) {
  const value = String(error);
  const code = value.match(/[A-Z][A-Z0-9_]{3,}:/)?.[0]?.slice(0,-1);
  return code ? `${code} — ${codeHelp[code] ?? value.slice(value.indexOf(':')+1).trim()}` : value;
}
export default function DedicatedServerPanel() {
  const [servers,setServers]=useState<DedicatedServerManifest[]>([]);
  const [serverId,setServerId]=useState('');
  const [status,setStatus]=useState<DedicatedProcessState>('Stopped');
  const [logs,setLogs]=useState<DedicatedServerLog[]>([]);
  const [players,setPlayers]=useState<DedicatedServerPlayer[]>([]);
  const [backups,setBackups]=useState<DedicatedServerBackup[]>([]);
  const [details,setDetails]=useState<{java_17_available:boolean}|null>(null);
  const [archive,setArchive]=useState('');
  const [newId,setNewId]=useState('');
  const [displayName,setDisplayName]=useState('');
  const [progress,setProgress]=useState<DedicatedImportProgress|null>(null);
  const [command,setCommand]=useState('');
  const [backupName,setBackupName]=useState('backup');
  const [bind,setBind]=useState('127.0.0.1');
  const [trustedLan,setTrustedLan]=useState(false);
  const [port,setPort]=useState(25565);
  const [viewDistance,setViewDistance]=useState(8);
  const [simulationDistance,setSimulationDistance]=useState(5);
  const [onlineMode,setOnlineMode]=useState(false);
  const [busy,setBusy]=useState(false);
  const [error,setError]=useState('');
  const [message,setMessage]=useState('');

  const selected=useMemo(()=>servers.find(s=>s.server_id===serverId),[servers,serverId]);
  const stopped=status==='Stopped';
  const running=status==='Running';
  const busyWorld=!stopped;
  const refreshServers=useCallback(async()=>{
    const values=await dedicatedServer.list();
    setServers(values);
    if(!serverId && values.length) setServerId(values[0].server_id);
  },[serverId]);
  const refreshSelected=useCallback(async()=>{
    if(!serverId) return;
    const [s,l,p,b,d]=await Promise.all([
      dedicatedServer.status(serverId),dedicatedServer.logs(serverId),dedicatedServer.players(serverId),
      dedicatedServer.backups(serverId),dedicatedServer.details(serverId)
    ]);
    setStatus(s.state); setLogs(l.slice(-500)); setPlayers(p); setBackups(b); setDetails(d);
  },[serverId]);
  useEffect(()=>{ void refreshServers().catch(e=>setError(errorCode(e))); },[]);
  useEffect(()=>{ if(serverId) void refreshSelected().catch(e=>setError(errorCode(e))); },[serverId,refreshSelected]);
  useEffect(()=>{
    let active=true;
    const timer=window.setInterval(()=>{ if(active && serverId) void refreshSelected().catch(e=>setError(errorCode(e))); },2500);
    return ()=>{active=false;window.clearInterval(timer);};
  },[serverId,refreshSelected]);
  useEffect(()=>{
    let unsubscribe:(()=>void)|undefined;
    let active=true;
    void subscribeDedicatedServerEvents((name,payload:any)=>{
      if(!active || payload?.server_id!==serverId) return;
      if(name==='server:state-changed') {
        const next=payload.to ?? payload.state;
        if(states.includes(next)) setStatus(next);
      } else if(name==='server:log') {
        setLogs(old=>[...old,{stream:payload.stream,line:payload.line}].slice(-500));
      } else if(name==='server:import-progress') {
        setProgress(payload);
      } else if(name==='server:startup-ready') {
        setStatus('Running'); setMessage('Server đã báo startup-ready.');
      } else if(name==='server:crashed') setStatus('Crashed');
      else if(name==='server:oom') {setStatus('OomDetected');setMessage('Phát hiện Java OutOfMemoryError. Kiểm tra giới hạn RAM Java 17 và log.');}
      else if(name==='server:player-joined') setMessage(`${payload.username} joined`);
      else if(name==='server:player-left') setMessage(`${payload.username} left`);
      else if(name==='server:backup-completed') setMessage('Backup hoàn tất.');
    }).then(fn=>{unsubscribe=fn;}).catch(e=>setError(errorCode(e)));
    return ()=>{active=false;unsubscribe?.();};
  },[serverId]);

  const run=async(action:()=>Promise<unknown>)=>{
    setBusy(true);setError('');setMessage('');
    try { await action(); if(serverId) await refreshSelected(); await refreshServers(); }
    catch(e){setError(errorCode(e));}
    finally{setBusy(false);}
  };
  const chooseZip=async()=>{
    const value=await open({multiple:false,filters:[{name:'Minecraft Server Pack',extensions:['zip']}]});
    if(typeof value==='string') setArchive(value);
  };
  const importPack=()=>run(async()=>{
    if(!archive || !newId.trim() || !displayName.trim()) throw new Error('Nhập ZIP, server ID và tên server.');
    const result=await dedicatedServer.importPack(archive,newId.trim(),displayName.trim());
    setServerId(result.manifest.server_id);setProgress(null);setMessage('Import server pack hoàn tất.');
  });
  const send=()=>run(async()=>{
    const value=command.trim();
    if(/^\/?stop$/i.test(value)) throw new Error('STOP_COMMAND_RESERVED: dùng nút Graceful Stop để gọi stop_gracefully(), không gửi lệnh stop trong console.');
    await dedicatedServer.command(serverId,value);setCommand('');
  });
  const saveConfig=()=>run(()=>dedicatedServer.updateConfig(serverId,{bind,port,trustedLan,viewDistance,simulationDistance,onlineMode}));
  const createBackup=()=>run(()=>dedicatedServer.createBackup(serverId,backupName));
  const restore=(backup:DedicatedServerBackup)=>run(async()=>{
    if(backup.status!=='valid') throw new Error('BACKUP_MANIFEST_INVALID: backup manifest không hợp lệ.');
    if(!window.confirm('Restore backup? World hiện tại sẽ được giữ lại ở thư mục world.pre-restore-*; thao tác không xóa world cũ.')) return;
    const result=await dedicatedServer.restoreBackup(serverId,backup.backup_id);
    setMessage(`Restore xong. World cũ được giữ tại: ${result.preserved_world ?? '(không có world cũ)'}`);
  });

  return <section className="panel dedicated-server-panel">
    <div className="section-head"><div><h2>Dedicated Server (Self-Hosted)</h2><p className="muted">Server độc lập; dữ liệu và vòng đời không dùng chung Client Instances.</p></div><button onClick={()=>void run(refreshServers)}>Refresh</button></div>
    {error && <div className="notice" role="alert"><strong>{error}</strong></div>}
    {message && <div className="item" role="status">{message}</div>}
    <section className="panel-sub">
      <h3>Import Server Pack ZIP</h3>
      <div className="form-row"><input aria-label="Server pack ZIP" value={archive} readOnly placeholder="Chọn file server pack .zip"/><button onClick={()=>void chooseZip()}>Browse ZIP</button></div>
      <div className="form-row"><label>Server ID<input value={newId} onChange={e=>setNewId(e.target.value)} placeholder="my-forge-server" maxLength={64}/></label><label>Display name<input value={displayName} onChange={e=>setDisplayName(e.target.value)} placeholder="My Forge Server" maxLength={128}/></label></div>
      <button className="primary" disabled={busy || !archive || !newId.trim() || !displayName.trim()} onClick={()=>void importPack()}>Import server pack</button>
      {progress && <div><p>{progress.stage}: {progress.entries_processed}/{progress.total_entries} entries · {progress.bytes_extracted.toLocaleString()} bytes</p><progress max={progress.total_entries || 1} value={progress.total_entries ? progress.entries_processed : 0}/></div>}
      <p className="muted">Lỗi import hiển thị mã gốc: INVALID_SERVER_PACK, UNSAFE_ARCHIVE_ENTRY, JAVA_17_NOT_FOUND, JAVA_VERSION_MISMATCH, FORGE_LAUNCHER_NOT_FOUND.</p>
    </section>
    <section className="panel-sub">
      <h3>Server instance</h3>
      <div className="form-row"><select aria-label="Dedicated server" value={serverId} onChange={e=>setServerId(e.target.value)}><option value="">Chọn dedicated server</option>{servers.map(s=><option key={s.server_id} value={s.server_id}>{s.display_name} · {s.server_id}</option>)}</select>
        <span className={`chip state-${status.toLowerCase()}`}>{status}</span></div>
      {selected && <div className="item"><strong>{selected.display_name}</strong><span>Minecraft {selected.minecraft_version} · {selected.loader}</span><span>Java 17: {details?.java_17_available ? 'available' : 'not found'}</span></div>}
      <div className="form-row">
        <button className="primary" disabled={!serverId || busy || !stopped} onClick={()=>void run(()=>dedicatedServer.start(serverId))}>Start</button>
        <button disabled={!serverId || busy || !(running || status==='Starting')} onClick={()=>void run(()=>dedicatedServer.stop(serverId))}>Graceful Stop</button>
        <button disabled={!serverId || busy || !(status==='Crashed'||status==='OomDetected')} onClick={()=>void run(()=>dedicatedServer.resetCrash(serverId))}>Reset crash state</button>
      </div>
      {status==='Crashed' && <div className="notice">Server crashed. Kiểm tra log và crash report trước khi Start lại.</div>}
      {status==='OomDetected' && <div className="notice">OOM được phát hiện riêng với crash thường. Kiểm tra Xmx / giới hạn RAM Java 17 và log trước khi chạy lại.</div>}
    </section>
    <section className="panel-sub">
      <h3>Network & server.properties</h3>
      <p className="muted">Local only mặc định bind 127.0.0.1. Trusted LAN chỉ chấp nhận IPv4 riêng RFC1918 cụ thể.</p>
      <div className="form-row"><label><input type="checkbox" checked={trustedLan} disabled={!stopped} onChange={e=>{setTrustedLan(e.target.checked);setBind(e.target.checked?'192.168.1.10':'127.0.0.1');}}/> Trusted LAN (opt-in)</label>
      <label>Bind IPv4<input value={bind} disabled={!stopped} onChange={e=>setBind(e.target.value)}/></label>
      <label>Port<input type="number" min={1} max={65535} value={port} disabled={!stopped} onChange={e=>setPort(Number(e.target.value))}/></label></div>
      <div className="form-row"><label>View distance<input type="number" min={1} max={32} value={viewDistance} disabled={!stopped} onChange={e=>setViewDistance(Number(e.target.value))}/></label>
      <label>Simulation distance<input type="number" min={1} max={32} value={simulationDistance} disabled={!stopped} onChange={e=>setSimulationDistance(Number(e.target.value))}/></label>
      <label><input type="checkbox" checked={onlineMode} disabled={!stopped} onChange={e=>setOnlineMode(e.target.checked)}/> online-mode</label></div>
      {trustedLan && <div className="notice">Cảnh báo D-001: offline-mode (online-mode=false) chỉ dùng trên mạng LAN tin cậy. Không expose ra Internet công cộng.</div>}
      <button disabled={!serverId || busy || !stopped} onClick={()=>void saveConfig()}>Save config</button>
      {!stopped && <p className="muted">Khóa chỉnh sửa cấu hình khi server không ở trạng thái Stopped.</p>}
    </section>
    <section className="panel-sub">
      <h3>Live Console</h3>
      <pre className="logbox" aria-label="Dedicated server console">{logs.slice(-500).map((l,i)=>`[${l.stream}] ${l.line}`).join('\n') || 'Chưa có log.'}</pre>
      <div className="form-row"><input aria-label="Server console command" value={command} disabled={!running} onChange={e=>setCommand(e.target.value)} onKeyDown={e=>{if(e.key==='Enter' && running && command.trim()) void send();}} placeholder="say hello"/><button disabled={!running || busy || !command.trim()} onClick={()=>void send()}>Send</button></div>
      <p className="muted">Tối đa 500 dòng hiển thị. Lệnh stop hoặc /stop bị chặn; dùng Graceful Stop.</p>
    </section>
    <section className="panel-sub">
      <h3>Players</h3>
      {players.length ? players.map(player=><div className="item" key={player.uuid}><strong>{player.username ?? '(username unavailable)'}</strong><span className="mono">{player.uuid}</span></div>) : <p className="muted">Không có metadata player hoặc server chưa ghi nhận người chơi.</p>}
    </section>
    <section className="panel-sub">
      <h3>Backups</h3>
      <div className="form-row"><input aria-label="Backup name" value={backupName} onChange={e=>setBackupName(e.target.value)} disabled={!stopped} maxLength={80}/><button disabled={!serverId || busy || busyWorld} onClick={()=>void createBackup()}>Create backup</button></div>
      {busyWorld && <p className="muted">BACKUP_WORLD_BUSY — Backup và Restore chỉ khả dụng khi Stopped.</p>}
      {backups.map(backup=><div className="item" key={backup.backup_id}><strong>{backup.backup_id}</strong><span>{backup.files_count} files · {backup.total_bytes.toLocaleString()} bytes</span><span>Manifest: {backup.status}</span>
        <button disabled={!stopped || busy || backup.status!=='valid'} onClick={()=>void restore(backup)}>Restore</button>
        {backup.status!=='valid' && <small>Restore bị khóa: backup manifest hỏng/thiếu hoặc đường dẫn không an toàn.</small>}
      </div>)}
      <p className="muted">Restore giữ nguyên world hiện tại bằng cách chuyển nó sang world.pre-restore-*; không xóa world cũ.</p>
    </section>
  </section>;
}
