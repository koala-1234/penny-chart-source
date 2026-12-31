// Options > Sync, first block: the member account that keeps the PCs in step (account-sync.mjs does the work).
import {t as l10n} from './i18n.mjs';
const S=window.pennyAccountSync,el=(tag,props,...kids)=>{const n=Object.assign(document.createElement(tag),props);n.append(...kids.flat().filter(k=>k!=null&&k!==false));return n;};
const JOIN='https://penny-chart.dorytossy.workers.dev/app/';
const style=document.createElement('style');style.textContent=`
#optionsDialog .acct-form{display:flex;gap:8px;flex-wrap:wrap;align-items:end;margin:10px 0}
#optionsDialog .acct-form label{display:grid;gap:4px;font-size:12px;color:#adadad}
#optionsDialog .acct-form input{width:170px}
#optionsDialog .acct-kinds{display:flex;flex-wrap:wrap;gap:6px 16px;margin:10px 0}
#optionsDialog .acct-kinds label{display:flex;gap:6px;align-items:center;font-size:12.5px}
#optionsDialog .acct-dev{display:flex;gap:10px;align-items:center;flex-wrap:wrap;font-size:12.5px;margin:6px 0}
.acct-ask{width:min(760px,94vw);max-height:84vh;padding:18px;border:1px solid #353535;border-radius:12px;background:#161616;color:#dedede}
.acct-ask::backdrop{background:#0009}.acct-ask h3{margin:0 0 6px;font-size:16px}.acct-ask p{margin:0 0 12px;color:#adadad;font-size:12.5px}
.acct-ask__list{max-height:52vh;overflow:auto;display:grid;gap:10px;margin:12px 0}
.acct-ask__row{border:1px solid #303030;border-radius:9px;padding:10px;background:#101010}.acct-ask__row b{font-size:12.5px}
.acct-ask__two{display:grid;grid-template-columns:1fr 1fr;gap:8px;margin-top:8px}
.acct-ask__two label{display:flex;gap:8px;align-items:start;border:1px solid #353535;border-radius:8px;padding:8px;font-size:12.5px;white-space:pre-wrap;overflow-wrap:anywhere;cursor:pointer}
.acct-ask__two label:has(input:checked){border-color:#4f8cff}
.acct-ask__foot{display:flex;gap:8px;justify-content:flex-end;flex-wrap:wrap}
`;document.head.append(style);
const kindName=k=>l10n('acct.kind.'+k);
const errorText=code=>{const known=['network','bad_credentials','invalid_id','rate_limited','blocked','not_signed_in','too_large','secure_storage'];return l10n('acct.err.'+(known.includes(code)?code:'server'));};
function line(){
 const {acct,state,conflicts,big,at}=S.status(),when=at?S.when(at):'';
 if(!acct.signedIn)return state.mode==='out'?['warn',errorText('not_signed_in')]:['off',l10n('acct.off')];
 if(state.mode==='error')return ['warn',errorText(state.code)+(when?' · '+l10n('acct.last',{p0:when}):'')];
 if(conflicts.length)return ['warn',l10n('acct.ask',{p0:conflicts.length})];
 if(big.length)return ['warn',l10n('acct.big',{p0:big.map(kindName).join(', ')})];
 if(!at||state.mode==='busy'&&!at)return ['off',l10n('acct.busy')];
 return ['ok',l10n('acct.ok',{p0:when})];
}
// what a colliding item is called, and one side of it in words
function itemName(c){const k=c.key.replace(/^[a-z]\|/,'');if(c.kind==='watch')return c.key.startsWith('i|')?(c.mine||c.theirs)?.symbol||k:l10n('acct.group',{p0:k});if(c.kind==='drawings')return k.split('|')[0].split(':').pop();if(c.kind==='scripts')return (c.mine||c.theirs)?.name||k;return k.split('|')[0];}
function sideText(c,v){
 if(v===undefined)return l10n('acct.none');if(typeof v==='string')return v;
 if(c.kind==='memos')return v.text;if(c.kind==='watch')return [v.name,v.label].filter(Boolean).join(' · ');
 if(c.kind==='drawings')return [v.tool,v.text?.value,...(v.points||[]).slice(0,2).map(p=>p.price)].filter(x=>x!=null&&x!=='').join(' · ');
 if(c.kind==='layout-pc')return l10n('acct.layoutTabs',{p0:v.tabs?.length||1});if(c.kind==='scripts')return l10n('acct.codeLines',{p0:String(v.code||'').split('\n').length});
 return v===true?l10n('acct.on'):v===false?l10n('acct.offValue'):(v.name||v.tool||JSON.stringify(v).slice(0,160));
}
// a new collision opens the chooser by itself, once: after "later" it waits behind the button until something else collides
const asked=new Set(),mark=c=>JSON.stringify([c.kind,c.key,c.mine??null,c.theirs??null]);
function popup(){const s=S.status();if(s.state.mode==='busy'||!s.conflicts.some(c=>!asked.has(mark(c)))||document.hidden||!document.hasFocus()||document.querySelector('dialog[open]:not(#optionsDialog)')||document.activeElement?.closest?.('input,textarea,[contenteditable]')||window.grid?.active?.()?.widget?.draw?.activeTool?.())return;ask();}
setInterval(popup,2000);
function ask(){
 const list=S.status().conflicts;if(!list.length||document.querySelector('.acct-ask'))return;for(const c of list)asked.add(mark(c));
 const box=el('dialog',{className:'acct-ask'}),rows=el('div',{className:'acct-ask__list'}),picks=[];
 list.forEach((c,i)=>{const pick={kind:c.kind,key:c.key,pick:null};picks.push(pick);
  const side=(name,v,title)=>{const r=el('input',{type:'radio',name:'acct-pick-'+i,value:name});r.onchange=()=>{pick.pick=name;save.disabled=picks.some(p=>!p.pick);};return el('label',{},r,el('span',{},el('b',{textContent:title}),'\n',sideText(c,v)));};
  rows.append(el('div',{className:'acct-ask__row'},el('b',{textContent:kindName(c.kind)+' · '+itemName(c)}),el('div',{className:'acct-ask__two'},side('mine',c.mine,l10n('acct.mine')),side('theirs',c.theirs,l10n('acct.theirs')))));});
 const all=name=>()=>{for(const r of rows.querySelectorAll(`input[value=${name}]`)){r.checked=true;r.onchange();}};
 const save=el('button',{type:'button',textContent:l10n('acct.save'),disabled:true,onclick:async()=>{box.close();await S.settle(picks);}});
 box.append(el('h3',{textContent:l10n('acct.askTitle')}),el('p',{textContent:l10n('acct.askHint')}),
  el('div',{className:'acct-ask__foot'},el('button',{type:'button',textContent:l10n('acct.allMine'),onclick:all('mine')}),el('button',{type:'button',textContent:l10n('acct.allTheirs'),onclick:all('theirs')})),rows,
  el('div',{className:'acct-ask__foot'},el('button',{type:'button',textContent:l10n('acct.later'),onclick:()=>box.close()}),save));
 box.addEventListener('close',()=>box.remove());document.body.append(box);box.showModal();
}
S.ask=ask;
function build(panel){
 const root=el('section',{className:'op-sec',id:'acctSync'});root.style.display='block';panel.prepend(root);
 const text=el('span',{id:'acctText'}),box=el('div',{className:'syncbox off'},el('i',{className:'sdot'}),text),body=el('div'),msg=el('div',{className:'hint',id:'acctMsg'});msg.setAttribute('role','status');
 root.append(el('h3',{textContent:l10n('acct.title')}),box,body,msg);let shown='';
 const openJoin=()=>window.tossDesk.openLink(JOIN);
 function signedOut(){
  const id=el('input',{type:'text',id:'acctId',autocomplete:'username',spellcheck:false,maxLength:20,value:S.status().acct.id||''}),pw=el('input',{type:'password',id:'acctPw',autocomplete:'current-password',maxLength:128}),go=el('button',{type:'submit',id:'acctGo',textContent:l10n('acct.login')});
  const form=el('form',{className:'acct-form'},el('label',{},l10n('acct.id'),id),el('label',{},l10n('acct.pw'),pw),go,el('button',{type:'button',id:'acctJoin',textContent:l10n('acct.join'),onclick:openJoin}));
  form.onsubmit=async e=>{e.preventDefault();e.stopPropagation();go.disabled=true;msg.textContent=l10n('acct.logging');try{const s=await S.login(id.value.trim(),pw.value);msg.textContent=s.termsNeeded?l10n('acct.terms'):'';}catch(x){msg.textContent=errorText(x.message);}finally{pw.value='';go.disabled=false;}};
  body.replaceChildren(el('p',{className:'hint',textContent:l10n('acct.hint')}),form,el('p',{className:'hint',textContent:l10n('acct.privacy')}));
 }
 function signedIn(){
  const off=S.off(),kinds=el('div',{className:'acct-kinds'},S.KINDS.map(k=>{const c=el('input',{type:'checkbox',checked:!off.has(k),value:k});c.onchange=()=>S.setOff([...kinds.querySelectorAll('input:not(:checked)')].map(x=>x.value));return el('label',{},c,kindName(k));}));
  const give=(name,label)=>{const d=S.devices(name);if(!d.length)return null;const pick=el('select',{},d.map(x=>el('option',{value:x.device,textContent:x.device+' · '+S.when(x.at)})));pick.setAttribute('aria-label',label);return el('div',{className:'acct-dev'},el('span',{textContent:label}),pick,el('button',{type:'button',textContent:l10n('acct.take'),onclick:async()=>{try{const ok=await S.take(name,pick.value);msg.textContent=ok?l10n(name==='indicators'?'acct.tookIndicators':'acct.tookLayout',{p0:l10n('acct.screenOf',{p0:pick.value})}):l10n('acct.err.server');}catch(e){msg.textContent=e.message;}}}));};
  const row=el('div',{className:'sync-row'},el('button',{type:'button',id:'acctNow',textContent:l10n('acct.now'),onclick:()=>void S.sync()}),S.status().conflicts.length?el('button',{type:'button',id:'acctAsk',textContent:l10n('acct.askOpen'),onclick:ask}):null,el('button',{type:'button',id:'acctOut',textContent:l10n('acct.logout'),onclick:async()=>{await S.logout();msg.textContent=l10n('acct.loggedOut');}}));
  body.replaceChildren(row,el('p',{className:'hint',textContent:l10n('acct.kinds')}),kinds,...[give('indicators',l10n('acct.fromIndicators')),give('layout-pc',l10n('acct.fromLayout'))].filter(Boolean),el('p',{className:'hint',textContent:l10n('acct.privacy')}));
 }
 function paint(){
  const s=S.status(),[cls,t]=line();box.className='syncbox '+cls;text.textContent=(s.acct.signedIn?s.acct.id+' · ':'')+t;
  // the parts below are rebuilt only when they change, so typing and open lists are left alone
  const sig=JSON.stringify([s.acct.signedIn,s.acct.id,s.conflicts.length,s.acct.signedIn&&['indicators','layout-pc'].map(n=>S.devices(n).map(d=>[d.device,d.at]))]);if(sig===shown)return;shown=sig;s.acct.signedIn?signedIn():signedOut();
 }
 document.addEventListener('account-sync',paint);paint();
}
let tries=0;const mount=()=>{const panel=document.querySelector('#options-sync');if(panel?.dataset.ready){if(!panel.querySelector('#acctSync'))build(panel);return;}if(tries++<150)setTimeout(mount,200);};mount();
// the pill in the title bar shows the account while no phone is linked (lan-sync.mjs asks)
S.pill=()=>{const s=S.status();if(!s.acct.signedIn)return null;const [cls,t]=line();return {cls,pill:s.at?S.when(s.at):s.acct.id,text:s.acct.id+' · '+t};};
