import React, { useState } from 'react';
import { ButtonItem, ConfirmModal, PanelSectionRow, showModal } from '@decky/ui';

type Revision = {id: string; createdAt: number; conflict: boolean};
type Group = {
  groupId: string; title: string; scopeDigest: string; enabled: boolean; pending?: boolean; alternative?:string; differences?:string[];
  binding: {status: string; sources: {root: string; path: string; type: string; include?: string[]; exclude?: string[]; depth?:number; files?: string[]; properties?: {section:string;key:string}[]}[]};
  localStatus: string; head: Revision | null; history: Revision[];
};
export type CloudReport = {groups: Group[]; offline?:boolean; personalAppEnabled?:boolean; administrativelyEnabled?:boolean; interrupted?:boolean};
export type CloudAction = {action: string; enabled?:boolean; group?:string; scope?:string; head?:string; source?:string; decision?:string; key?:string};

export function CloudSaves({request}:{request:(action:CloudAction)=>Promise<CloudReport>}) {
  const [data,setData]=useState<CloudReport>();
  const [message,setMessage]=useState('');
  const [busy,setBusy]=useState(false);
  async function run(action:CloudAction){
    setBusy(true);setMessage('');
    try{ setData(await request(action)); }catch(e){setData(undefined);setMessage(e instanceof Error?e.message:'Cloud Saves unavailable');}
    finally{setBusy(false);}
  }
  function confirm(title:string,body:string,action:CloudAction){
    showModal(<ConfirmModal strTitle={title} strDescription={body} onOK={()=>void run(action)}/>);
  }
  return <>
    <PanelSectionRow><ButtonItem disabled={busy} onClick={()=>void run({action:'inspect'})}>{busy?'Checking Cloud Saves…':'Cloud Saves'}</ButtonItem></PanelSectionRow>
    {message&&<PanelSectionRow>{message}</PanelSectionRow>}
    {data?.personalAppEnabled!==undefined&&<PanelSectionRow><ButtonItem disabled={busy} onClick={()=>void run({action:'appPolicy',enabled:!data.personalAppEnabled})}>{data.personalAppEnabled?'Disable Cloud Saves for this app':'Re-enable Cloud Saves for this app'}</ButtonItem></PanelSectionRow>}
    {data?.interrupted&&<PanelSectionRow><ButtonItem disabled={busy} onClick={()=>confirm('Undo interrupted restore?','Restore local files from before this operation.',{action:'rollback'})}>Undo interrupted restore</ButtonItem></PanelSectionRow>}
    {data?.offline&&<PanelSectionRow>Offline · Last known local status</PanelSectionRow>}
    {!data?.offline&&data?.groups.length===0&&<PanelSectionRow>No applicable save groups for the installed build.</PanelSectionRow>}
    {data?.groups.map(g=>{
      const target={group:g.groupId,scope:g.scopeDigest};
      if(!data.offline && g.enabled && g.alternative && g.head){
        const local=g.history.find(r=>r.id===g.alternative);
        return <React.Fragment key={g.groupId}>
          <PanelSectionRow>{g.title} · Choose which saves to use</PanelSectionRow>
          {g.differences?.length ? <PanelSectionRow>{g.differences.join(', ')}</PanelSectionRow> : null}
          {([['Local saves','useAlternative',local],['Cloud saves','keepHead',g.head]] as const).map(([label,decision,revision])=>
            <PanelSectionRow key={decision}><ButtonItem disabled={busy} description={revision ? new Date(revision.createdAt*1000).toLocaleString() : undefined}
              onClick={()=>confirm(label,g.title,{...target,action:'decide',source:g.alternative,head:g.head!.id,decision,key:crypto.randomUUID()})}>{label}</ButtonItem></PanelSectionRow>)}
        </React.Fragment>;
      }
      const sources=g.binding.sources.map(s=>[s.root+'/'+s.path,s.type,...(s.depth===undefined?[]:[`Depth ${s.depth}`]),...(s.exclude??[]).map(x=>`Exclude ${x}`),...(s.files??s.include??s.properties?.map(p=>p.section+'/'+p.key)??[])].join(' · ')).join('\n');
      return <React.Fragment key={g.groupId}>
        <PanelSectionRow>{g.title}{!data.offline && ` · Server policy ${g.enabled?'enabled':'disabled'}`} · This device · {g.localStatus}{g.pending?' · Upload pending':''}</PanelSectionRow>
        {!data.offline && data.administrativelyEnabled!==false && data.personalAppEnabled!==false && !g.head && <PanelSectionRow>No remote snapshot</PanelSectionRow>}
        {data?.administrativelyEnabled!==false&&data?.personalAppEnabled!==false&&g.binding.status==='approved'&&<PanelSectionRow><ButtonItem disabled={busy} onClick={()=>confirm(g.enabled?'Disable Cloud Saves':'Enable Cloud Saves',sources,{...target,action:g.enabled?'disable':'enable'})}>{g.enabled?'Disable':'Review and enable'}</ButtonItem></PanelSectionRow>}
        {!data?.offline&&data?.administrativelyEnabled!==false&&data?.personalAppEnabled!==false&&g.enabled&&<>
          {g.pending&&<PanelSectionRow><ButtonItem disabled={busy} onClick={()=>void run({...target,action:'retry'})}>Retry pending upload</ButtonItem></PanelSectionRow>}
          <PanelSectionRow><ButtonItem disabled={busy} onClick={()=>confirm('Import local data into this account?',sources,{...target,action:'import'})}>{g.localStatus==='Review required'?'Review local ownership and import':'Import local saves'}</ButtonItem></PanelSectionRow>
          {g.head&&<PanelSectionRow><ButtonItem disabled={busy} onClick={()=>confirm('Apply current cloud revision?',sources,{...target,action:'pull'})}>Apply cloud saves</ButtonItem></PanelSectionRow>}
          {g.history.map(r=><React.Fragment key={r.id}>
            <PanelSectionRow>{new Date(r.createdAt*1000).toLocaleString()}{r.conflict?' · Conflict':''}</PanelSectionRow>
            {g.head && r.id!==g.head.id && (r.conflict?['keepHead','useAlternative']:['restore']).map(decision=>{
              const label=({keepHead:'Use current cloud saves and remove alternative-only local entries',useAlternative:'Use alternative revision',restore:'Restore revision'})[decision];
              return <PanelSectionRow key={decision}><ButtonItem disabled={busy} onClick={()=>confirm(label!,new Date(r.createdAt*1000).toLocaleString(),{...target,action:'decide',source:r.id,head:g.head!.id,decision,key:crypto.randomUUID()})}>{label}</ButtonItem></PanelSectionRow>;
            })}
          </React.Fragment>)}
        </>}
      </React.Fragment>;
    })}
  </>;
}
