import {CloudSaves, type CloudAction, type CloudReport} from './cloud.tsx';
import React, { useEffect, useRef, useState } from 'react';
import { callable, definePlugin, routerHook, toaster } from '@decky/api';
import { ButtonItem, DropdownItem, Focusable, Navigation, Tabs, ConfirmModal, PanelSection, PanelSectionRow, showModal, Spinner, TextField, ToggleField } from '@decky/ui';
import { artwork, details, pendingCleanupIssues, reconcile, steamId } from './steam.ts';
import type { Bridge, CatalogApp, Observation, ShortcutVisibility } from './steam.ts';
import { accountTarget } from './account.ts';
import { describeInstalled, formatBytes, removalPrompt } from './installed.ts';

type Profile = { username?: string; userId?:string; id: string; origin: string; name: string; authenticated: boolean; status: string; lastSync: number | null };
type Status = { cloudStates:string[]; transfers: {state:string; progress:number; total:number}[]; privacyPending: number; runtimes: string[]; windowsRuntime: string | null; profiles: Profile[]; library: string; usage: { writableInstallationsLogicalBytes: number }; version: string; coreVersion: string };
type Steam = Parameters<typeof reconcile>[1];
const environment = window as unknown as {
  SteamClient?: { Apps?: Steam; System?: { OpenInSystemBrowser?(url: string): void } };
  collectionStore?: ShortcutVisibility['collection'];
  App?: { m_CurrentUser?: { strSteamID?: string } };
};
const deckyReleases = 'https://github.com/viktorliho/app-depot-client/releases';
const account = () => steamId(environment.App?.m_CurrentUser?.strSteamID ?? '');
const steam = () => environment.SteamClient?.Apps ?? {};
const bridgeReady = () => Boolean(steam().AddShortcut && steam().RegisterForAppDetails);
type Candidate = { name: string; origin: string };
type Probe = { connected: boolean; guest: boolean; appCount: number };
type Result<T> = { ok: true; value: T } | { ok: false; code: string };
const request = callable<[string, ...unknown[]], Result<unknown>>('request');
const messages: Record<string, string> = {
  release_unavailable: 'Could not check GitHub releases. Try again later.',
  authentication_required: 'This server requires authentication to access its catalog.',
  anonymous_reading_disabled: 'This server requires authentication to access its catalog. Use an access token or ask the administrator to enable anonymous reading.',
  invalid_token: 'This server rejected the access token. Check it and try again.',
  invalid_url: 'Enter a valid HTTP or HTTPS Server address.',
  http_consent_required: 'Enable Allow unencrypted HTTP before connecting to this address.',
  catalog_forbidden: 'This account is not allowed to read the catalog.',
  unsupported_protocol: 'This endpoint does not provide a compatible App Depot Server API.',
  server_unavailable: 'The Server is unavailable. Check the address and try again.',
  timeout: 'The Server did not respond in time. Try again.',
  tls_failure: 'The HTTPS certificate or TLS connection could not be verified.',
  server_error: 'The Server could not complete this request.',
  secret_service_unavailable: 'Secret Service is unavailable or the saved credential is missing. Unlock the user keyring and try again.',
  saved_credentials: 'This Server already has a saved token. Synchronize its existing profile to keep that configuration.',
  discovery_unavailable: 'LAN discovery is unavailable. Enter the Server address manually.',
  reset_failed: 'Local reset failed. Close games and other App Depot operations, check storage and credential access, then retry.',
  uninstall_busy: 'Close the game and pause or cancel active downloads before uninstalling.',
  uninstall_incomplete: 'Uninstall could not finish safely. Reopen Installed to retry recovery.',
  uninstall_stale: 'Local content changed. Refresh Installed and confirm the current selection.',
  package_metadata_invalid: 'The installed Decky package metadata is invalid. Reinstall from Desktop Mode.',
  shortcut_ownership: 'Steam shortcut ownership could not be verified. The entry was preserved.',
  shortcut_ambiguous: 'Steam returned conflicting shortcut identities. The entries were preserved.',
  shortcut_changed: 'Steam shortcut settings changed during inspection. Synchronize again.',
  shortcut_unconfirmed: 'Steam has not confirmed this shortcut. Synchronize again after Steam saves the library.',
  shortcut_identity: 'Steam returned an unexpected shortcut ID.',
  shortcut_storage: 'Steam account storage is unavailable.',
  shortcut_launcher: 'The shortcut launcher path could not be verified.',
  identity_changed: 'The Server or account identity changed. Review the connection and sign in again.',
  internal: 'App Depot could not complete this operation. Check the plugin diagnostics.',
};

class ConnectionFailure extends Error {
  constructor(code: string) { super(messages[code] ?? messages.internal); this.code = code; }
  readonly code: string;
}

function rpcMethod<A extends unknown[], T>(method: string) {
  return async (...args: A): Promise<T> => {
    let result: Result<unknown>;
    try {
      result = await request(method, ...args);
    } catch {
      throw new ConnectionFailure('internal');
    }
    if (!result.ok) throw new ConnectionFailure(result.code);
    return result.value as T;
  };
}
const setRuntime = rpcMethod<[string], boolean>('set_runtime');
const statusRpc = rpcMethod<[], Status>('status');
const discover = rpcMethod<[], Candidate[]>('discover');
const test = rpcMethod<[string, string, boolean], Probe>('test');
const configure = rpcMethod<[string, string, boolean], string>('configure');
type PairState={state:string;code?:string;verification?:string;profile?:string;username?:string};
const pairStart=rpcMethod<[string,boolean],PairState>('pair_start');
const pairStatus=rpcMethod<[],PairState>('pair_status');
const pairCancel=rpcMethod<[],PairState>('pair_cancel');
const passwordLogin=rpcMethod<[string,boolean,string,string],{profile:string;username:string}>('password_login');
const logout=rpcMethod<[string],{revoked:boolean}>('logout');
type PersonalApp={id:string;name:string;favorite:boolean;hidden:boolean;private:boolean};
const preference=rpcMethod<[string,string,string,boolean,boolean],boolean>("preference");
const cloudPanel = rpcMethod<[string,string,string,CloudAction],CloudReport>("cloud_panel");
const privateLibrary = rpcMethod<[string], {user: string; apps: PersonalApp[]}>('private_library');
const privatePlay = rpcMethod<[string,string,string], void>('private_play');
const catalog = rpcMethod<[string, boolean], CatalogApp[]>('catalog');
type LocalApp = { id: string; name: string; profile: string; profileName: string; origin: string;
  revision: string; states: string[]; runtimeBytes: number; downloadBytes: number; blocked: boolean };
const resetClient = rpcMethod<[string], {shortcuts:{appid:number; exe:string; options:string}[]; warning:boolean}>("reset");
const localApps = rpcMethod<[], LocalApp[]>('installed');
const uninstall = rpcMethod<[string, string, string], { removed: boolean; cleanupComplete: boolean }>('uninstall');
const gridStates = rpcMethod<[string], { profile: string; app: string; modes: boolean[]; pending: boolean; privacyPending: boolean }[]>('grid_states');
const privacyCleanup = rpcMethod<[string, string, string, Observation], boolean>('privacy_cleanup');
type GridState = Awaited<ReturnType<typeof gridStates>>[number];
async function cleanPrivateBinding(id: string, item: GridState) {
  const appid = await rpc.binding(id, item.profile, item.app);
  if (appid === null || account() !== id) throw new Error('Private shortcut cleanup pending ownership verification');
  const observed = await details(steam(), appid);
  if (account() !== id) throw new Error('Steam account changed');
  if (await privacyCleanup(id,item.profile,item.app,observed)) {
    const apps = steam();
    if (!apps.SetShortcutName || account() !== id) throw new Error('Private shortcut cleanup pending');
    if (await apps.SetShortcutName(appid,'App Depot') === false) throw new Error('Steam rejected private shortcut cleanup');
    await wait();
    if (account() !== id) throw new Error('Steam account changed');
    await privacyCleanup(id,item.profile,item.app,await details(apps,appid));
  }
}

async function cleanPrivateBindings(id: string, states: GridState[]) {
  return await pendingCleanupIssues(states.filter(item => item.privacyPending), async item => {
    if (account() !== id) throw new Error('Steam account changed');
    await cleanPrivateBinding(id, item);
  });
}
const finishGrids = rpcMethod<[string, string, string], void>('finish_grids');
const gridRoles = ['steam.grid.vertical', 'steam.grid.horizontal'] as const;
const rpc: Bridge = {
  shortcut: rpcMethod('shortcut'),
  acknowledge: rpcMethod('acknowledge'),
  binding: rpcMethod('binding'),
  artwork: rpcMethod('artwork'),
};

type Background = { sync: string; artwork: string };
const background: Background = { sync: '', artwork: '' };
const backgroundListeners = new Set<(value: Background) => void>();
function reportBackground(kind: keyof Background, detail: string) {
  background[kind] = detail;
  for (const listener of backgroundListeners) listener({ ...background });
}
function diagnostic(error: unknown) {
  return error instanceof ConnectionFailure ? error.code : 'unexpected_error';
}
let lastOperations = 'Steam synchronization pending';
let work: Promise<void> | undefined;
let waitingForSteam = false;
const installed = new Map<string, boolean>();
const artworkRetry = new Set<string>();
const wait = () => new Promise<void>(resolve => setTimeout(resolve, 650));
const refresh = (profile: string): Promise<void> => {
  if (work) return work.catch(() => {}).then(() => refresh(profile));
  work = (async () => {
    let rows: CatalogApp[];
    try {
      rows = await catalog(profile, true);
    } catch (error) {
      const id = account();
      await cleanPrivateBindings(id, await gridStates(id));
      throw error;
    }
    waitingForSteam = !bridgeReady() || !environment.App?.m_CurrentUser?.strSteamID;
    if (waitingForSteam) throw new Error('Steam shortcut interface unavailable');
    const id = account();
    const artIssues: string[] = [];
    const problems = await reconcile(rpc, steam(), account, profile, rows, wait, (app, issues) => {
      const key = `${id}/${profile}/${app}`;
      if (issues.length) {
        artIssues.push(...issues);
        artworkRetry.add(key);
      } else artworkRetry.delete(key);
    }, { store: window.localStorage, collection: environment.collectionStore });
    problems.push(...await cleanPrivateBindings(id, await gridStates(id)));
    reportBackground('artwork', artIssues.length ? `${artIssues.length} artwork issue(s) · ${artIssues[0]}` : '');
    reportBackground('sync', problems.length ? `${problems.length} Steam reconciliation issue(s) · ${problems[0]}` : '');
    lastOperations = problems.length ? 'Synchronization finished with issues. See Diagnostics.' : `${rows.filter(row => !row.stale && row.shortcutEligible).length} Steam shortcuts reconciled`;
    for (const row of rows) installed.set(`${id}/${profile}/${row.id}`, row.downloaded);
  })().finally(() => { work = undefined; });
  return work;
};

async function observeInstallations() {
  if (work) return;
  work = (async () => {
    const id = account();
    const profiles = (await statusRpc()).profiles;
    const states = await gridStates(id);
    const issues = await cleanPrivateBindings(id, states);
    for (const profile of profiles) {
      const rows = await catalog(profile.id, false);
      const bindings = states.filter(item => item.profile === profile.id);
      const pendingForProfile = bindings.filter(item => item.pending);
      for (const { app } of pendingForProfile) {
        const row = rows.find(item => item.id === app);
        if (!row?.shortcutEligible || row.stale || row.downloaded || row?.installations.some(item => ['Preparing', 'Removing'].includes(item.state))) continue;
        const problems = await artwork(rpc, steam(), account, profile.id,
          { id: app, name: row?.name ?? 'App Depot', downloaded: false }, id, gridRoles);
        if (problems.length) issues.push(...problems);
        else {
          if (account() !== id) throw new Error('Steam account changed during artwork update');
          await finishGrids(id, profile.id, app);
          artworkRetry.delete(`${id}/${profile.id}/${app}`);
          installed.set(`${id}/${profile.id}/${app}`, false);
        }
      }
      for (const row of rows) {
        if (pendingForProfile.some(item => item.app === row.id) && !row.downloaded) continue;
        const key = `${id}/${profile.id}/${row.id}`;
        const modeChanged = installed.has(key)
          ? installed.get(key) !== row.downloaded
          : bindings.find(item => item.app === row.id)?.modes.some(mode => mode !== row.downloaded);
        if (!row.shortcutEligible || row.stale || (!modeChanged && !artworkRetry.has(key))) continue;
        const problems = await artwork(rpc, steam(), account, profile.id, row, id);
        if (problems.length) issues.push(...problems);
        else {
          artworkRetry.delete(key);
          installed.set(key, row.downloaded);
        }
      }
    }

    reportBackground('artwork', issues.length ? `${issues.length} artwork update issue(s) · ${issues[0]}` : '');
  })().catch(error => {
    reportBackground('artwork', diagnostic(error));
  }).finally(() => { work = undefined; });
  return work;
}

const sections = ['Overview', 'Library', 'Downloads', 'Cloud Saves', 'Servers', 'Settings', 'Updates', 'Diagnostics'] as const;
type Section = typeof sections[number];
type Release = {version:string; notes:string; newer:boolean};
const checkUpdates = rpcMethod<[], Release | null>('check_updates');
let checkedRelease: Release | null | undefined;
const releaseListeners = new Set<(release: Release | null) => void>();
const route = '/app-depot';
let opener: 'overview' | 'cloud' | undefined;
let returningToPanel = false;
function restorePanelFocus() {
  if (!returningToPanel || !opener) return;
  const button = document.querySelector<HTMLElement>(`[data-app-depot-opener="${opener}"] button`);
  if (button && button.getClientRects().length) {
    button.focus();
    returningToPanel = false;
    opener = undefined;
  }
}
function closeDepot() {
  Navigation.NavigateBack();
  if (opener) {
    returningToPanel = true;
    Navigation.OpenQuickAccessMenu();
    requestAnimationFrame(restorePanelFocus);
  }
}
function openDepot(section: Section = 'Overview') {
  opener = section === 'Cloud Saves' ? 'cloud' : 'overview';
  Navigation.Navigate(section === 'Cloud Saves' ? route + '/cloud' : route);
  Navigation.CloseSideMenus();
}

function AppDepot({fullscreen = false, initialSection = 'Overview'}: {fullscreen?: boolean; initialSection?:Section}) {
  const [section, setSection] = useState<Section>(initialSection);
  const [release, setRelease] = useState(checkedRelease);

  useEffect(() => {
    if (!fullscreen && returningToPanel) {
      const frame = requestAnimationFrame(restorePanelFocus);
      return () => cancelAnimationFrame(frame);
    }
  }, [fullscreen]);

  const [status, setStatus] = useState<Status>();
  const [rows, setRows] = useState<LocalApp[]>([]);
  const [privateRows,setPrivateRows] = useState<(PersonalApp & {profile:string;user:string})[]>([]);
  const [removal, setRemoval] = useState<{ app: LocalApp; started: number }>();
  const [elapsed, setElapsed] = useState(0);
  const removing = useRef(false);
  const [removeResult, setRemoveResult] = useState('');
  const [diagnostics, setDiagnostics] = useState({ ...background });
  const [inventoryIssue, setInventoryIssue] = useState('');

  const [manualOrigin, setOrigin] = useState('');
  const [token, setToken] = useState('');
  const [useToken, setUseToken] = useState(false);
  const [manual, setManual] = useState(false);
  const [selected, setSelected] = useState<Candidate>();
  const [candidates, setCandidates] = useState<Candidate[]>([]);
  const [showHidden,setShowHidden]=useState(false);
  const [pair,setPair]=useState<PairState>({state:"idle"});
  const [usePassword,setUsePassword]=useState(false);
  const [username,setUsername]=useState("");
  const [password,setPassword]=useState("");
  const [searching, setSearching] = useState(false);
  const [verified, setVerified] = useState<Record<string, string>>({});
  const [searched, setSearched] = useState(false);
  const [discoveryError, setDiscoveryError] = useState('');
  const [allowHttp, setAllowHttp] = useState(false);
  const target = accountTarget(status?.profiles ?? [], selected, manual);
  const origin = manual ? manualOrigin : target?.origin ?? '';
  const currentProfile = status?.profiles.find(p => p.origin === origin);
  const isHttp = /^http:\/\//i.test(origin.trim());
  const [message, setMessage] = useState('');
  const [busy, setBusy] = useState(false);

  useEffect(()=>{
    let active=true;
    if (!["starting","pending"].includes(pair.state)) return;
    const timer=setInterval(()=>{void pairStatus().then(async result=>{
      if (!active) return;
      setPair(result);
      if(result.state==="authorized" && result.profile){
        setPrivateRows([]); setRows([]);
        setMessage("Signed in as "+result.username);
        await refresh(result.profile); await update();
      }
    }).catch(()=>{if(active)setMessage("Pairing status unavailable");});},1000);
    return ()=>{active=false;clearInterval(timer);};
  },[pair.state]);
  async function update() {
    const info = await statusRpc();
    setStatus(info);
    setPrivateRows(previous=>previous.filter(row=>info.profiles.some(p=>p.id===row.profile && p.userId===row.user)));
    setRows(await localApps());
  }

  useEffect(() => {
    releaseListeners.add(setRelease);
    setRelease(checkedRelease);
    backgroundListeners.add(setDiagnostics);
    const check = () => { void update().then(() => setInventoryIssue(''), error => { setPrivateRows([]); setRows([]); setInventoryIssue(diagnostic(error)); }); };
    check();
    const timer = setInterval(check, 30_000);
    return () => { releaseListeners.delete(setRelease); backgroundListeners.delete(setDiagnostics); clearInterval(timer); };
  }, []);

  useEffect(() => {
    if (!removal) return;
    const timer = setInterval(() => setElapsed(Math.floor((performance.now() - removal.started) / 1000)), 1000);
    return () => clearInterval(timer);
  }, [removal]);

  async function confirmRemoval(app: LocalApp) {
    if (removing.current) return;
    removing.current = true;
    setElapsed(0);
    setRemoval({ app, started: performance.now() });
    setRemoveResult('');
    toaster.toast({ title: 'App Depot', body: `Uninstalling ${app.name}…`, playSound: false });
    try {
      const result = await uninstall(app.profile, app.id, app.revision);
      setRows(current => current.filter(row => row.id !== app.id || row.profile !== app.profile));
      setRemoveResult(result.cleanupComplete ? `${app.name} uninstalled.`
        : `${app.name} uninstalled. Some unused storage could not be reclaimed.`);
      void observeInstallations();
    } catch (error) {
      setRemoveResult(`${app.name}: ${error instanceof ConnectionFailure && error.code !== 'internal'
        ? error.message : 'Uninstall could not be confirmed. Refresh Installed before retrying.'}`);
    } finally {
      setRemoval(undefined);
      removing.current = false;
      void update().then(() => setInventoryIssue(''), error => { setPrivateRows([]); setRows([]); setInventoryIssue(diagnostic(error)); });
    }
  }

  function askUninstall(app: LocalApp) {
    if (removing.current) return;
    const modal = showModal(<ConfirmModal
      {...removalPrompt(app.name)}
      bDestructiveWarning strOKButtonText="Uninstall" strCancelButtonText="Cancel"
      onOK={() => { modal.Close(); void confirmRemoval(app); }}
      onCancel={() => modal.Close()} />);
  }

  async function search() {
    setSearching(true);
    setSearched(true);
    setCandidates([]);
    setDiscoveryError('');
    try {
      setCandidates(await discover());
    } catch (error) {
      setDiscoveryError(error instanceof Error ? error.message : messages.internal);
    } finally {
      setSearching(false);
    }
  }

  useEffect(() => {
    if (fullscreen && section === 'Servers' && status && status.profiles.length === 0 && !searched) void search();
  }, [status, searched, fullscreen, section]);

  function choose(candidate?: Candidate) {
    setSelected(candidate);
    setManual(!candidate);
    setOrigin(candidate?.origin ?? '');
    setUseToken(false);
    setToken('');
    setPassword('');
    setUsePassword(false);
    setAllowHttp(false);
    setMessage('');
  }

  async function operation(action: () => Promise<void>) {
    setBusy(true);
    setMessage('');
    try {
      await action();
      await update();
    } catch (error) {
      if (error instanceof ConnectionFailure && error.code === 'anonymous_reading_disabled') setUseToken(true);
      setMessage(error instanceof Error ? error.message : messages.internal);
    } finally {
      setBusy(false);
    }
  }

  const transfers = status?.transfers ?? [];
  const active = transfers.filter(job => !['Paused', 'Failed'].includes(job.state));
  const cloudStates = status?.cloudStates ?? [];
  const cloudIssues = [...new Set(cloudStates.filter(state => !['Synced','Disabled','Enabled','Registered','Synchronizing'].includes(state)))];
  const openCloud = () => { if (fullscreen) setSection('Cloud Saves'); else openDepot('Cloud Saves'); };
  const issueLabels = [...new Set(cloudIssues.map(state => ['Conflict','Review required','Interrupted restore','Upload pending','Offline pending'].includes(state) ? state : 'Needs attention'))];
  const firstProfile = status?.profiles[0];
  const otherProfiles = (status?.profiles.length ?? 0) - 1;
  const connectionSummary = firstProfile
    ? [firstProfile.name, firstProfile.username ?? (firstProfile.authenticated ? 'Sign-in required' : 'Guest'),
       firstProfile.status, otherProfiles > 0 ? '+' + otherProfiles + ' more' : ''].filter(Boolean).join(' · ')
    : status ? 'No server connected' : 'Loading connections…';
  const transferSummary = active.length === 1
    ? `${active[0].state} · ${formatBytes(active[0].progress)} / ${formatBytes(active[0].total)}`
    : `${active.length} active downloads`;
  const summary = <>
    <PanelSection title={fullscreen ? 'Overview' : undefined}>
      <PanelSectionRow>{connectionSummary}</PanelSectionRow>
      {!fullscreen && <PanelSectionRow><div data-app-depot-opener="overview"><ButtonItem onClick={() => openDepot()}>Open App Depot</ButtonItem></div></PanelSectionRow>}
      <PanelSectionRow><ButtonItem disabled={busy || !status?.profiles.length} onClick={() => operation(async () => {
        for (const profile of status?.profiles ?? []) await refresh(profile.id);
        setMessage(lastOperations);
      })}>Synchronize library</ButtonItem></PanelSectionRow>
      <PanelSectionRow>{status ? transferSummary : 'Loading downloads…'}{transfers.some(j => j.state === 'Failed') && ' · Download failed'}</PanelSectionRow>
      <PanelSectionRow>Cloud Saves · {status ? cloudStates.length + ' save groups' : 'Loading…'}</PanelSectionRow>
      {cloudIssues.length > 0 && <PanelSectionRow><div data-app-depot-opener="cloud"><ButtonItem onClick={openCloud} description={issueLabels.join(' · ')}>Review Cloud Saves</ButtonItem></div></PanelSectionRow>}
      <PanelSectionRow>{release === undefined ? 'Plugin updates not checked' : release?.newer ? 'Update available · ' + release.version : 'No newer supported release'}</PanelSectionRow>
      {Boolean(status?.privacyPending) && <PanelSectionRow>{status?.privacyPending} private shortcut cleanup(s) pending Steam verification.</PanelSectionRow>}
      {diagnostics.sync && <PanelSectionRow>Steam synchronization needs attention.</PanelSectionRow>}
    </PanelSection>
  </>;
  const feedback = <div role="status" style={{overflowWrap:'anywhere'}}>{message || (inventoryIssue && 'Local status unavailable. See Diagnostics.')}</div>;
  if (!fullscreen) return <div style={{overflowWrap:'anywhere'}}>{summary}{feedback}</div>;
  const content: Record<Section, React.ReactNode> = {
    Overview: summary,
    Servers: <><PanelSection title="Account">
      {!target && !manual && <PanelSectionRow><ButtonItem onClick={() => choose()}>Sign in to a server</ButtonItem></PanelSectionRow>}
      {(target || manual) && <>
        {manual ? <PanelSectionRow><TextField label="Server URL" value={origin}
          onChange={event => { setOrigin(event.target.value); setAllowHttp(false); setToken(''); setMessage(''); }} /></PanelSectionRow>
          : <PanelSectionRow><div>{origin}</div><div>{currentProfile
              ? `${currentProfile.username ?? (currentProfile.authenticated ? 'Sign-in required' : 'Guest')} · ${currentProfile.status}`
              : 'New connection'}</div></PanelSectionRow>}
        {isHttp && <PanelSectionRow><ToggleField label="Allow unencrypted HTTP"
          description="HTTP sends passwords, pairing codes and access tokens without transport encryption. Only enable this if you accept that someone on the network could read the token."
          checked={allowHttp} onChange={setAllowHttp} disabled={busy} /></PanelSectionRow>}
        <PanelSectionRow><ButtonItem disabled={busy||!origin||(isHttp&&!allowHttp)||["starting","pending"].includes(pair.state)}
          description="Device sessions use Secret Service, or a private owner-only credential file if unavailable."
          onClick={()=>operation(async()=>setPair(await pairStart(origin.trim(),isHttp&&allowHttp)))}>{currentProfile?.authenticated ? 'Switch account with Quick Connect' : 'Sign in with Quick Connect'}</ButtonItem></PanelSectionRow>
        {pair.state!=="idle" && <PanelSectionRow><div role="status">{pair.state==="pending"
          ? `Open ${pair.verification} and approve code ${pair.code}` : pair.state.replaceAll("_"," ")}</div></PanelSectionRow>}
        {["starting","pending"].includes(pair.state)&&<PanelSectionRow><ButtonItem onClick={()=>operation(async()=>setPair(await pairCancel()))}>Cancel pairing</ButtonItem></PanelSectionRow>}
        <PanelSectionRow><ToggleField label="Sign in with password" checked={usePassword} onChange={setUsePassword}/></PanelSectionRow>
        {usePassword&&<>
          <PanelSectionRow><TextField label="Username" value={username} onChange={e=>setUsername(e.target.value)}/></PanelSectionRow>
          <PanelSectionRow><TextField label="Password" bIsPassword value={password} onChange={e=>setPassword(e.target.value)}/></PanelSectionRow>
          <PanelSectionRow><ButtonItem disabled={busy||!password||!username||!origin||(isHttp&&!allowHttp)} onClick={()=>operation(async()=>{
            const secret=password;setPassword("");setPrivateRows([]);setRows([]);
            const result=await passwordLogin(origin.trim(),isHttp&&allowHttp,username,secret);
            await refresh(result.profile);setMessage("Signed in as "+result.username);
          })}>Sign in</ButtonItem></PanelSectionRow></>}
        <PanelSectionRow><ToggleField label="Use an access token" checked={useToken} disabled={busy}
          description="Guest access includes only Public Published items. Use a token to access other items you have permission to read."
          onChange={checked => { setUseToken(checked); if (!checked) setToken(''); }} /></PanelSectionRow>
        {useToken && <PanelSectionRow><TextField label="Access token" bIsPassword value={token}
          onChange={event => setToken(event.target.value)} /></PanelSectionRow>}
        <PanelSectionRow><ButtonItem layout="below" disabled={busy || !origin || (isHttp && !allowHttp) || (useToken && !token)}
          onClick={() => operation(async () => {
            const result = await test(origin.trim(), useToken ? token : '', isHttp && allowHttp);
            setVerified(previous => ({ ...previous, [origin.trim()]: result.guest ? 'Guest verified' : 'Token verified' }));
            setMessage(result.guest
              ? `Guest access verified. ${result.appCount} Public Published Apps are currently accessible.`
              : 'Authenticated catalog access verified.');
          })}>Test connection</ButtonItem></PanelSectionRow>
        <PanelSectionRow><ButtonItem layout="below" disabled={busy || !origin || (isHttp && !allowHttp) || (useToken && !token)}
          onClick={() => operation(async () => {
            const profile = await configure(origin.trim(), useToken ? token : '', isHttp && allowHttp);
            setToken('');
            setVerified(previous => ({ ...previous, [origin.trim()]: useToken ? 'Token verified' : 'Guest verified' }));
            await refresh(profile);
            setMessage(useToken ? lastOperations : `Guest · ${lastOperations}. Guest access includes only Public Published items.`);
          })}>{useToken ? 'Sign in with access token' : 'Continue as Guest'}</ButtonItem></PanelSectionRow>
      </>}
      {status?.profiles.map(profile => <PanelSectionRow key={profile.id}>
        <ButtonItem layout="below" disabled={busy} description={`${profile.origin.startsWith("http://") ? "HTTP · unencrypted · " : ""}${profile.username ?? (profile.authenticated ? "Sign-in required" : "Guest")} · ${profile.status} · ${profile.lastSync ? new Date(profile.lastSync).toLocaleString() : 'Never synchronized'}`}
          onClick={() => operation(async () => { await refresh(profile.id); setMessage(lastOperations); })}>
          Synchronize {profile.origin}
        </ButtonItem>
      </PanelSectionRow>)}
      {status?.profiles.filter(p=>p.authenticated).map(p=><PanelSectionRow key={"logout"+p.id}><ButtonItem disabled={busy} onClick={()=>operation(async()=>{setPrivateRows([]);setRows([]); const result=await logout(p.id);await update();await refresh(p.id);setMessage(result.revoked?"Signed out. Device session revoked.":"Signed out locally.");})}>Sign out of {p.name}</ButtonItem></PanelSectionRow>)}
    </PanelSection>
    <PanelSection title="Server connections">
      {status?.profiles.filter(p => p.origin !== origin).map(p =>
        <PanelSectionRow key={p.id}><ButtonItem disabled={busy} onClick={() => choose(p)}>
          Manage {p.origin}
        </ButtonItem></PanelSectionRow>)}
      {searching && <PanelSectionRow><div role="status">Searching for App Depot Servers…</div></PanelSectionRow>}
      {discoveryError && <PanelSectionRow>{discoveryError}</PanelSectionRow>}
      {searched && !searching && !discoveryError && !candidates.length && <PanelSectionRow>No Servers discovered</PanelSectionRow>}
      {candidates.map(candidate => <PanelSectionRow key={candidate.origin}>
        <ButtonItem layout="below" disabled={busy} description={`${candidate.origin} · ${verified[candidate.origin] ?? 'Unverified'}`}
          onClick={() => choose(candidate)}>{candidate.name}</ButtonItem>
      </PanelSectionRow>)}
      <PanelSectionRow><ButtonItem layout="below" disabled={searching || busy} onClick={search}>Discover Servers</ButtonItem></PanelSectionRow>
      <PanelSectionRow><ButtonItem layout="below" disabled={busy} onClick={() => choose()}>Enter address manually</ButtonItem></PanelSectionRow>
    </PanelSection>
</>,
    Library: <>    <PanelSection title="Personal library">
      {status?.profiles.filter(profile=>profile.authenticated).map(profile=><PanelSectionRow key={profile.id}>
        <ButtonItem disabled={busy} onClick={()=>operation(async()=>{
          setPrivateRows([]);
          const result=await privateLibrary(profile.id);
          setPrivateRows(result.apps.map(app=>({...app,profile:profile.id,user:result.user})));
        })}>Browse authorized applications · {profile.name}</ButtonItem>
      </PanelSectionRow>)}
      {privateRows.some(app=>app.hidden)&&<PanelSectionRow><ToggleField label="Show hidden applications" checked={showHidden} onChange={setShowHidden}/></PanelSectionRow>}
      {privateRows.filter(app=>showHidden||!app.hidden).sort((a,b)=>Number(b.favorite)-Number(a.favorite)).map(app=><React.Fragment key={app.profile+"/"+app.user+"/"+app.id}>
        <PanelSectionRow>{app.name}</PanelSectionRow>
        {app.private&&<PanelSectionRow><ButtonItem disabled={busy} onClick={()=>operation(async()=>{
          setPrivateRows([]);await privatePlay(app.profile,app.user,app.id);
        })}>Play</ButtonItem></PanelSectionRow>}
        {([[app.favorite?"Remove favorite":"Favorite",!app.favorite,app.hidden],[app.hidden?"Restore":"Hide",app.favorite,!app.hidden]] as const).map(([label,favorite,hidden])=>
          <PanelSectionRow key={label}><ButtonItem disabled={busy} onClick={()=>operation(async()=>{
            await preference(app.profile,app.user,app.id,favorite,hidden);
            setPrivateRows(rows=>rows.map(v=>v.profile===app.profile && v.user===app.user && v.id===app.id?{...v,favorite,hidden}:v));
            if (hidden !== app.hidden) await refresh(app.profile);
          })}>{label}</ButtonItem></PanelSectionRow>)}
      </React.Fragment>)}
    </PanelSection>
    <PanelSection title="Installed">
      {removal && <PanelSectionRow><div role="status" style={{ display: 'flex', gap: 8, alignItems: 'center' }}>
        <Spinner style={{ width: 18, height: 18 }} /> Uninstalling {removal.app.name} · {elapsed}s
      </div></PanelSectionRow>}
      {(removal && !rows.some(row => row.id === removal.app.id && row.profile === removal.app.profile)
        ? [...rows, removal.app] : rows).map(row => {
        const item = describeInstalled(row, removal?.app, elapsed);
        return <PanelSectionRow key={item.key}>
          <ButtonItem layout="inline" label={<span style={{ overflowWrap: 'anywhere' }}>{item.label}</span>}
            description={item.active ? undefined : item.description}
            disabled={item.disabled} onClick={() => askUninstall(row)}>Uninstall</ButtonItem>
        </PanelSectionRow>;
      })}
      {!rows.length && !removal && <PanelSectionRow>{inventoryIssue ? 'Installed list unavailable' : 'No local installations'}</PanelSectionRow>}
      {removeResult && <PanelSectionRow><div role="status">{removeResult}</div></PanelSectionRow>}
    </PanelSection>
</>,
    Downloads: <PanelSection title="Downloads and operations">
      {transfers.map((job, index) => <PanelSectionRow key={index}>{job.state} · {formatBytes(job.progress)} / {formatBytes(job.total)}</PanelSectionRow>)}
      {!transfers.length && <PanelSectionRow>No pending downloads</PanelSectionRow>}
      {rows.filter(row => row.blocked).map(row => <PanelSectionRow key={row.profile + row.id}>{row.name} · Operation in progress</PanelSectionRow>)}
    </PanelSection>,
    'Cloud Saves': <PanelSection title="Cloud Saves">
      {rows.map(row => {
        const user = status?.profiles.find(p => p.id === row.profile)?.userId;
        return user && <React.Fragment key={row.profile + user + row.id}><PanelSectionRow>{row.name}</PanelSectionRow>
          <CloudSaves request={action => cloudPanel(row.profile,user,row.id,action)}/></React.Fragment>;
      })}
      {!rows.some(row => status?.profiles.some(p => p.id === row.profile && p.userId)) && <PanelSectionRow>No signed-in installations</PanelSectionRow>}
    </PanelSection>,
    Settings: <PanelSection title="Settings">
      <PanelSectionRow><ButtonItem disabled={busy} onClick={()=>{
        const modal=showModal(<ConfirmModal strTitle="Reset App Depot?" strDescription="Close games first. This permanently removes local installations, downloads, managed dependencies and prefixes, servers, accounts and settings. External game data may remain. Server data and remote cloud saves will not be deleted."
          bDestructiveWarning strOKButtonText="Reset App Depot" strCancelButtonText="Cancel"
          onCancel={()=>modal.Close()} onOK={()=>{modal.Close();void operation(async()=>{
            let owner='';
            try { owner=account(); } catch { /* Steam may be offline. */ }
            const result=await resetClient(owner);
            const apps=steam();
            for (const item of result.shortcuts) {
              try {
                const observed=await details(apps,item.appid);
                if (!apps.RemoveShortcut || account()!==owner || observed.exe.replace(/^"|"$/g,'')!==item.exe || observed.launchoptions!==item.options) { result.warning=true; continue; }
                apps.RemoveShortcut(item.appid);
              } catch { result.warning=true; }
            }
            for (const key of Object.keys(localStorage)) if (key.startsWith('app-depot:hidden/')) localStorage.removeItem(key);
            setRows([]);setPrivateRows([]);setStatus(undefined);choose();setUsername('');setPair({state:'idle'});
            setVerified({});setSection('Servers');setMessage(result.warning?'Local reset complete. Some Steam shortcuts may remain.':'Local reset complete. Connect a server to get started.');
          });}}/>);
      }}>Reset App Depot…</ButtonItem></PanelSectionRow>
      {Boolean(status?.runtimes.length) && <DropdownItem label="Default Windows runtime" selectedOption={status?.windowsRuntime}
        strDefaultLabel="Select runtime" disabled={busy} rgOptions={status!.runtimes.map(path => {
          const [executable, parent, distribution] = path.split('/').reverse();
          return {data:path, label:executable === 'proton' ? parent : executable === 'wine' && distribution !== 'usr' ? 'Wine · ' + distribution : 'Wine'};
        })} onChange={option => void operation(async () => { await setRuntime(option.data); })}/>}
      {status && !status.runtimes.length && <PanelSectionRow>No compatible runtime found</PanelSectionRow>}
    </PanelSection>,
    Updates: <PanelSection title="Plugin updates">
      <PanelSectionRow>{status ? `Installed · ${status.version}` : 'Loading version…'}</PanelSectionRow>
      <PanelSectionRow>Installation requires Desktop Mode. Open the Decky release and run AppDepot-Decky-Installer.desktop.</PanelSectionRow>
      <PanelSectionRow>{environment.SteamClient?.System?.OpenInSystemBrowser
        ? <ButtonItem onClick={() => environment.SteamClient?.System?.OpenInSystemBrowser?.(deckyReleases)}>
            Official GitHub Releases
          </ButtonItem>
        : <a href={deckyReleases} target="_blank" rel="noopener noreferrer">Official GitHub Releases</a>}
      </PanelSectionRow>
      <PanelSectionRow><ButtonItem disabled={busy} onClick={() => operation(async () => {
        checkedRelease = await checkUpdates();
        for (const listener of releaseListeners) listener(checkedRelease);
      })}>Check for updates</ButtonItem></PanelSectionRow>
      {release && <PanelSectionRow>Latest release · {release.version}{release.newer && ' · Update available'}</PanelSectionRow>}
      {release === null && <PanelSectionRow>No supported Decky release found</PanelSectionRow>}
      {release?.notes && <PanelSectionRow><div style={{whiteSpace:'pre-wrap'}}>{release.notes}</div></PanelSectionRow>}
    </PanelSection>,
    Diagnostics: <PanelSection title="Diagnostics">
      <PanelSectionRow><div style={{ overflowWrap: 'anywhere' }}>
        {status?.windowsRuntime && <div>Windows runtime · {status.windowsRuntime}</div>}
        {status && <div>{status.library} · Runtime storage {formatBytes(status.usage.writableInstallationsLogicalBytes)}</div>}
        <div>Core {status?.coreVersion ?? 'unavailable'} · {bridgeReady() ? 'Steam bridge available' : 'Steam bridge unavailable'}</div>
        <div>Sync · {diagnostics.sync || lastOperations}</div>
        {diagnostics.artwork && <div>Artwork · {diagnostics.artwork}</div>}
        {inventoryIssue && <div>Installed list · {inventoryIssue}</div>}
      </div></PanelSectionRow>
    </PanelSection>
  };
  return <Focusable onCancel={event => {event.stopPropagation(); closeDepot();}}
    style={{boxSizing:'border-box', height:'100%', padding:'8vh 3vw', overflowWrap:'anywhere'}}>
    <h2>App Depot</h2>
    <Tabs autoFocusContents activeTab={section} onShowTab={setSection} tabs={sections.map(id => ({id, title:id,
      content:<div style={{height:'65vh', overflowY:'auto', maxWidth:1100, margin:'0 auto'}}>{content[id]}{feedback}</div>
    }))}/>
  </Focusable>;
}

export default definePlugin(() => {
  routerHook.addRoute(route, () => <AppDepot fullscreen />, {exact:true});
  routerHook.addRoute(route + '/cloud', () => <AppDepot fullscreen initialSection="Cloud Saves" />, {exact:true});
  let stopped = false;
  let nextCatalogRefresh = 0;
  let starting = false;
  const start = async () => {
    if (starting) return;
    starting = true;
    try {
      waitingForSteam = !bridgeReady() || !environment.App?.m_CurrentUser?.strSteamID;
      if (waitingForSteam) return;
      const failures: string[] = [];
      for (const profile of (await statusRpc()).profiles) {
        if (stopped) return;
        try { await refresh(profile.id); } catch (error) { failures.push(diagnostic(error)); }
      }
      if (failures.length) reportBackground('sync', failures.join(', '));
      nextCatalogRefresh = Date.now() + 600_000;
    } catch (error) {
      reportBackground('sync', diagnostic(error));
      nextCatalogRefresh = Date.now() + 600_000;
    } finally {
      starting = false;
    }
  };
  const launchIssue = rpcMethod<[], string | null>('launch_issue');
  let lastIssue: string | null = null;
  const issueTimer = setInterval(async () => {
    try {
      const issue = await launchIssue();
      if (!stopped && issue && issue !== lastIssue) {
        lastIssue = issue;
        toaster.toast({ title: 'App Depot · Steam game display unavailable',
          body: 'Switch to Desktop Mode, then return to Gaming Mode and press Play again.', duration: 10000 });
      }
    } catch { /* The Loader may be restarting. */ }
  }, 4000);
  const initial = setTimeout(() => { void start(); }, 1800);
  const timer = setInterval(() => {
    if (work || starting) return;
    if (waitingForSteam || Date.now() >= nextCatalogRefresh) void start();
    else void observeInstallations();
  }, 30_000);
  return {
    name: 'App Depot', titleView: <div>App Depot</div>,
    content: <AppDepot />, icon: <span aria-hidden>↓</span>,
    onDismount: () => { routerHook.removeRoute(route); routerHook.removeRoute(route + '/cloud'); stopped = true; clearInterval(timer); clearInterval(issueTimer); clearTimeout(initial); },
  };
});
