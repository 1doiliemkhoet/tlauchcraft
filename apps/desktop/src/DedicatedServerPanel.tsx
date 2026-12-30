import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { open } from '@tauri-apps/plugin-dialog';
import { canBackupWorld, canEditServerConfig, canRestoreBackup, d001Warning, processDiagnosis, isDedicatedProcessState } from './dedicatedServerState';
import { dedicatedServer, subscribeDedicatedServerEvents, type DedicatedProcessState, type DedicatedServerManifest, type DedicatedServerBackup, type DedicatedServerPlayer, type DedicatedServerLog, type DedicatedImportProgress } from './backend';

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
type ConsoleHandle = { ready:boolean; afterSequence:number; append:(items:DedicatedServerLog[])=>void };
const DedicatedServerConsole = memo(function DedicatedServerConsole({serverId,running,busy,onSend,handle}:{serverId:string;running:boolean;busy:boolean;onSend:(value:string)=>void;handle:ConsoleHandle}) {
  const [logs,setLogs]=useState<DedicatedServerLog[]>([]);
  const [command,setCommand]=useState('');
  const [following,setFollowing]=useState(true);
  const consoleRef=useRef<HTMLPreElement|null>(null);
  const autoScrollRef=useRef(true);
  const append=useCallback((items:DedicatedServerLog[])=>{
    const fresh=items.filter(item=>item.sequence>handle.afterSequence);
    if(!fresh.length)return;
    handle.afterSequence=Math.max(handle.afterSequence,...fresh.map(item=>item.sequence));
    setLogs(old=>[...old,...fresh].slice(-400));
  },[handle]);
  useEffect(()=>{
    let active=true;handle.ready=false;handle.afterSequence=0;handle.append=append;setLogs([]);
    void dedicatedServer.logs(serverId).then(initial=>{if(!active)return;const bounded=initial.slice(-400);setLogs(bounded);handle.afterSequence=bounded.length ? bounded[bounded.length-1].sequence : 0;handle.ready=true;}).catch(()=>{if(active)handle.ready=true;});
    return()=>{active=false;handle.ready=false;handle.append=()=>{};};
  },[serverId,handle,append]);
  useEffect(()=>{const el=consoleRef.current;if(el&&autoScrollRef.current)el.scrollTop=el.scrollHeight;},[logs]);
  const send=()=>{const value=command.trim();if(!value||!running||busy)return;onSend(value);setCommand('');};
  return <section className="panel-sub"><h3>Live Console</h3>
    <pre ref={consoleRef} className="logbox" aria-label="Dedicated server console" onScroll={e=>{const el=e.currentTarget;autoScrollRef.current=el.scrollHeight-el.scrollTop-el.clientHeight<48;setFollowing(autoScrollRef.current);}}>{logs.map(log=>`[${log.stream}] ${log.line}`).join('\\n')||'Chưa có log.'}</pre>
    <div className="form-row"><input aria-label="Server console command" value={command} disabled={!running} onChange={e=>setCommand(e.target.value)} onKeyDown={e=>{if(e.key==='Enter'&&running&&command.trim())send();}} placeholder="say hello"/>
    <button disabled={!running||busy||!command.trim()} onClick={send}>Send</button>
    {!following&&<button onClick={()=>{autoScrollRef.current=true;setFollowing(true);const el=consoleRef.current;if(el)el.scrollTop=el.scrollHeight;}}>Cuộn xuống cuối</button>}
    <button onClick={()=>setLogs([])}>Xóa khung xem</button></div>
    <p className="muted">Giữ tối đa 400 dòng cuối; chỉ nhận delta log mới; tự cuộn dừng khi kéo lên.</p></section>;
});

export default function DedicatedServerPanel() {
  const [servers,setServers]=useState<DedicatedServerManifest[]>([]);
  const [serverId,setServerId]=useState('');
  const [status,setStatus]=useState<DedicatedProcessState>('Stopped');
  const [players,setPlayers]=useState<DedicatedServerPlayer[]>([]);
  const [backups,setBackups]=useState<DedicatedServerBackup[]>([]);
  const [details,setDetails]=useState<{java_17_available:boolean;java_17_checked:boolean}|null>(null);
  const [archive,setArchive]=useState('');
  const [newId,setNewId]=useState('');
  const [displayName,setDisplayName]=useState('');
  const [progress,setProgress]=useState<DedicatedImportProgress|null>(null);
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
  const pollInFlightRef=useRef(false);
  const pollSequenceRef=useRef(0);
  const consoleHandleRef=useRef<ConsoleHandle>({ready:false,afterSequence:0,append:()=>{}});
  const statusRef=useRef<DedicatedProcessState>(status);
  statusRef.current=status;

  const selected=useMemo(()=>servers.find(s=>s.server_id===serverId),[servers,serverId]);
  const stopped=canEditServerConfig(status);
  const running=status==='Running';
  const busyWorld=!canBackupWorld(status);
  const refreshServers=useCallback(async()=>{
    const values=await dedicatedServer.list();
    setServers(values);
    if(!serverId && values.length) setServerId(values[0].server_id);
  },[serverId]);
  const refreshSelected=useCallback(async()=>{
    if(!serverId || pollInFlightRef.current) return;
    pollInFlightRef.current=true;
    try {
      const [s,p,b,d]=await Promise.all([
        dedicatedServer.status(serverId),dedicatedServer.players(serverId),
        dedicatedServer.backups(serverId),dedicatedServer.details(serverId)
      ]);
      setStatus(old=>old===s.state?old:s.state);
      setPlayers(old=>JSON.stringify(old)===JSON.stringify(p)?old:p);
      setBackups(old=>JSON.stringify(old)===JSON.stringify(b)?old:b);
      setDetails(old=>JSON.stringify(old)===JSON.stringify(d)?old:d);
    } finally { pollInFlightRef.current=false; }
  },[serverId]);
  useEffect(()=>{ void refreshServers().catch(e=>setError(errorCode(e))); },[]);
  useEffect(()=>{ if(serverId) void refreshSelected().catch(e=>setError(errorCode(e))); },[serverId,refreshSelected]);
  useEffect(()=>{
    if(!serverId) return;
    const sequence=++pollSequenceRef.current;
    let disposed=false;
    let timer:number|undefined;
    const current=()=>!disposed && pollSequenceRef.current===sequence;
    const delayFor=(state:DedicatedProcessState)=>state==='Running'?2500:state==='Stopped'?10000:5000;
    const schedule=(delay:number)=>{if(current()&&!document.hidden&&timer===undefined)timer=window.setTimeout(()=>{timer=undefined;void poll();},delay);};
    const poll=async()=>{
      if(!current()||document.hidden)return;
      if(pollInFlightRef.current){schedule(100);return;}
      pollInFlightRef.current=true;
      let nextDelay=delayFor(statusRef.current);
      try{
        const [next,playersNow,backupsNow,detailsNow]=await Promise.all([
          dedicatedServer.status(serverId),dedicatedServer.players(serverId),
          dedicatedServer.backups(serverId),dedicatedServer.details(serverId)
        ]);
        nextDelay=delayFor(next.state);
        const ch=consoleHandleRef.current;
        const delta=ch.ready?await dedicatedServer.logsSince(serverId,ch.afterSequence):null;
        if(current()&&!document.hidden){
          setStatus(old=>old===next.state?old:next.state);
          setPlayers(old=>JSON.stringify(old)===JSON.stringify(playersNow)?old:playersNow);
          setBackups(old=>JSON.stringify(old)===JSON.stringify(backupsNow)?old:backupsNow);
          setDetails(old=>JSON.stringify(old)===JSON.stringify(detailsNow)?old:detailsNow);
          if(delta){if(delta.logs.length)ch.append(delta.logs);ch.afterSequence=Math.max(ch.afterSequence,delta.next_sequence);}
        }
      }catch(e){if(current()&&!document.hidden)setError(errorCode(e));}
      finally{pollInFlightRef.current=false;if(current()&&!document.hidden)schedule(nextDelay);}
    };
    const onVisibility=()=>{if(document.hidden){if(timer!==undefined)window.clearTimeout(timer);timer=undefined;}else if(current()&&timer===undefined)schedule(0);};
    document.addEventListener('visibilitychange',onVisibility);
    schedule(2500);
    return()=>{disposed=true;if(pollSequenceRef.current===sequence)pollSequenceRef.current++;if(timer!==undefined)window.clearTimeout(timer);document.removeEventListener('visibilitychange',onVisibility);};
  },[serverId]);
  useEffect(()=>{
    let unsubscribe:(()=>void)|undefined;
    let active=true;
    void subscribeDedicatedServerEvents((name,payload:any)=>{
      if(!active) return;
      if(name==='server:import-progress') {
        if(payload?.server_id===newId.trim()) setProgress(payload);
        return;
      }
      if(payload?.server_id!==serverId) return;
      if(name==='server:state-changed') {
        const next=payload.to ?? payload.state;
        if(isDedicatedProcessState(next)) setStatus(next);
      } else if(name==='server:log') {
        // Console reads incremental sequence-based log deltas.
      } else if(name==='server:startup-ready') {
        setStatus('Running'); setMessage('Server đã báo startup-ready.');
      } else if(name==='server:crashed') setStatus('Crashed');
      else if(name==='server:oom') {setStatus('OomDetected');setMessage('Phát hiện Java OutOfMemoryError. Kiểm tra giới hạn RAM Java 17 và log.');}
      else if(name==='server:player-joined') setMessage(`${payload.username} joined`);
      else if(name==='server:player-left') setMessage(`${payload.username} left`);
      else if(name==='server:backup-completed') setMessage('Backup hoàn tất.');
    }).then(fn=>{unsubscribe=fn;}).catch(e=>setError(errorCode(e)));
    return ()=>{active=false;unsubscribe?.();};
  },[serverId,newId]);

  const run=useCallback(async(action:()=>Promise<unknown>)=>{
    setBusy(true);setError('');setMessage('');
    try { await action(); if(serverId) await refreshSelected(); await refreshServers(); }
    catch(e){setError(errorCode(e));}
    finally{setBusy(false);}
  },[serverId,refreshSelected,refreshServers]);
  const sendConsoleCommand=useCallback((value:string)=>run(async()=>{
    if(/^\/?stop$/i.test(value)) throw new Error('STOP_COMMAND_RESERVED: dùng nút Graceful Stop để gọi stop_gracefully(), không gửi lệnh stop trong console.');
    await dedicatedServer.command(serverId,value);
  }),[run,serverId]);
  const chooseZip=async()=>{
    const value=await open({multiple:false,filters:[{name:'Minecraft Server Pack',extensions:['zip']}]});
    if(typeof value==='string') setArchive(value);
  };
  const importPack=()=>run(async()=>{
    if(!archive || !newId.trim() || !displayName.trim()) throw new Error('Nhập ZIP, server ID và tên server.');
    const result=await dedicatedServer.importPack(archive,newId.trim(),displayName.trim());
    setServerId(result.manifest.server_id);setProgress(null);setMessage('Import server pack hoàn tất.');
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
      <div className="form-row"><label className="field-label">Server ID<input value={newId} onChange={e=>setNewId(e.target.value)} placeholder="my-forge-server" maxLength={64}/></label><label className="field-label">Display name<input value={displayName} onChange={e=>setDisplayName(e.target.value)} placeholder="My Forge Server" maxLength={128}/></label></div>
      <button className="primary" disabled={busy || !archive || !newId.trim() || !displayName.trim()} onClick={()=>void importPack()}>Import server pack</button>
      {progress && <div><p>{progress.stage}: {progress.entries_processed}/{progress.total_entries} entries · {progress.bytes_extracted.toLocaleString()} bytes</p><progress max={progress.total_entries || 1} value={progress.total_entries ? progress.entries_processed : 0}/></div>}
      <p className="muted">Lỗi import hiển thị mã gốc: INVALID_SERVER_PACK, UNSAFE_ARCHIVE_ENTRY, JAVA_17_NOT_FOUND, JAVA_VERSION_MISMATCH, FORGE_LAUNCHER_NOT_FOUND.</p>
    </section>
    <section className="panel-sub">
      <h3>Server instance</h3>
      <div className="form-row"><select aria-label="Dedicated server" value={serverId} onChange={e=>setServerId(e.target.value)}><option value="">Chọn dedicated server</option>{servers.map(s=><option key={s.server_id} value={s.server_id}>{s.display_name} · {s.server_id}</option>)}</select>
        <span className={`chip state-${status.toLowerCase()}`}>{status}</span></div>
      {selected && <div className="item"><strong>{selected.display_name}</strong><span>Minecraft {selected.minecraft_version} · {selected.loader}</span><span>Java 17: {details?.java_17_checked ? (details.java_17_available ? 'available' : 'not found') : 'not checked'}</span><button disabled={busy} onClick={()=>void run(async()=>{const available=await dedicatedServer.discoverJava17();setDetails(old=>old?{...old,java_17_available:available,java_17_checked:true}:old);})}>Kiểm tra Java 17</button></div>}
      <div className="form-row">
        <button className="primary" disabled={!serverId || busy || !stopped} onClick={()=>void run(()=>dedicatedServer.start(serverId))}>Start</button>
        <button disabled={!serverId || busy || !(running || status==='Starting')} onClick={()=>void run(()=>dedicatedServer.stop(serverId))}>Graceful Stop</button>
        <button disabled={!serverId || busy || !(status==='Crashed'||status==='OomDetected')} onClick={()=>void run(()=>dedicatedServer.resetCrash(serverId))}>Reset crash state</button>
      </div>
      {processDiagnosis(status) && <div className="notice">{processDiagnosis(status)}</div>}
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
      {d001Warning(trustedLan,onlineMode) && <div className="notice">{d001Warning(trustedLan,onlineMode)}</div>}
      <button disabled={!serverId || busy || !stopped} onClick={()=>void saveConfig()}>Save config</button>
      {!stopped && <p className="muted">Khóa chỉnh sửa cấu hình khi server không ở trạng thái Stopped.</p>}
    </section>
    <DedicatedServerConsole serverId={serverId} running={running} busy={busy} onSend={sendConsoleCommand} handle={consoleHandleRef.current}/>
    <section className="panel-sub">
      <h3>Players</h3>
      {players.length ? players.map(player=><div className="item" key={player.uuid}><strong>{player.username ?? '(username unavailable)'}</strong><span className="mono">{player.uuid}</span></div>) : <p className="muted">Không có metadata player hoặc server chưa ghi nhận người chơi.</p>}
    </section>
    <section className="panel-sub">
      <h3>Backups</h3>
      <div className="form-row"><input aria-label="Backup name" value={backupName} onChange={e=>setBackupName(e.target.value)} disabled={!stopped} maxLength={80}/><button disabled={!serverId || busy || busyWorld} onClick={()=>void createBackup()}>Create backup</button></div>
      {busyWorld && <p className="muted">BACKUP_WORLD_BUSY — Backup và Restore chỉ khả dụng khi Stopped.</p>}
      {backups.map(backup=><div className="item" key={backup.backup_id}><strong>{backup.backup_id}</strong><span>{backup.files_count} files · {backup.total_bytes.toLocaleString()} bytes</span><span>Manifest: {backup.status}</span>
        <button disabled={!canRestoreBackup(status,backup.status) || busy} onClick={()=>void restore(backup)}>Restore</button>
        {backup.status!=='valid' && <small>Restore bị khóa: backup manifest hỏng/thiếu hoặc đường dẫn không an toàn.</small>}
      </div>)}
      <p className="muted">Restore giữ nguyên world hiện tại bằng cách chuyển nó sang world.pre-restore-*; không xóa world cũ.</p>
    </section>
  </section>;
}
