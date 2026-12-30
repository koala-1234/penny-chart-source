// Penny Chart stage 0: webview init script (Tauri 2). Runs at document start after codec.cjs (globalThis.__pennyCodec) and after
// `window.__PENNY__ = {win, preloadName, overlay}`. Provides: fake require('electron') for the preload files (__pennyRunPreload),
// ipcRenderer over Tauri invoke/events/sync XHR, __pennyEval (win.eval), caption buttons (titleBarOverlay) and -webkit-app-region drag.
(function(){
 'use strict';
 if(window.__pennyShimInstalled)return;   // safe to run twice
 window.__pennyShimInstalled=true;
 const codec=globalThis.__pennyCodec;
 const P=window.__PENNY__=window.__PENNY__||{win:0,preloadName:null,overlay:null};
 // diagnostics: page main-thread stalls over 100 ms (read window.__pennyLag), first 30 s only
 {const lag=window.__pennyLag=[];let last=performance.now();const iv=setInterval(()=>{const n=performance.now(),d=n-last-50;if(d>100)lag.push([Math.round(n),Math.round(d)]);last=n;if(n>30000)clearInterval(iv);},50);}

 // ---- Tauri bridge (may not exist yet at document start: wait for it) ----
 const waiting=[];let pollTimer=0;
 const tauriReady=()=>!!(window.__TAURI_INTERNALS__&&typeof window.__TAURI_INTERNALS__.invoke==='function');
 function whenTauri(fn){
  if(tauriReady()&&!waiting.length){fn();return;}
  waiting.push(fn);
  if(!pollTimer)pollTimer=setInterval(()=>{if(!tauriReady())return;clearInterval(pollTimer);pollTimer=0;const q=waiting.splice(0);for(const f of q){try{f();}catch(e){console.error('[penny shim]',e);}}},5);
 }
 const tauriInvoke=(cmd,args)=>new Promise((resolve,reject)=>{whenTauri(()=>{window.__TAURI_INTERNALS__.invoke(cmd,args).then(resolve,reject);});});
 function toError(e){
  if(e instanceof Error)return e;
  let o=e;
  if(typeof e==='string'){try{const j=JSON.parse(e);if(j&&typeof j==='object')o=j;}catch(_){}}
  const err=new Error(o&&typeof o==='object'?String(o.message!==undefined?o.message:o.error!==undefined?o.error:JSON.stringify(o)):String(o));
  if(o&&typeof o==='object'&&o.code!==undefined)err.code=o.code;
  return err;
 }
 const decodeArgs=s=>{const v=typeof s==='string'?codec.decode(s):codec.dec(s);return Array.isArray(v)?v:[];};

 // ---- ipcRenderer ----
 const listeners=new Map();   // channel -> [{fn, orig}]
 const event={sender:null,senderId:0,ports:[]};
 let subscribed=false;
 function subscribe(){
  if(subscribed)return;subscribed=true;
  const tryListen=()=>{
   const ev=window.__TAURI__&&window.__TAURI__.event;
   if(!ev||typeof ev.listen!=='function'){setTimeout(tryListen,5);return;}
   ev.listen('penny-ipc',e=>{
    const p=e&&e.payload;if(!p||typeof p.ch!=='string')return;
    const list=listeners.get(p.ch);if(!list||!list.length)return;
    let args;try{args=decodeArgs(p.args);}catch(err){console.error('[penny shim] decode '+p.ch,err);return;}
    for(const l of list.slice()){try{l.fn(event,...args);}catch(err){console.error('[penny shim] listener '+p.ch,err);}}
   });
  };
  tryListen();
 }
 // Half of a cut emoji ('…'.slice(0,n)) is a lone surrogate. Electron passed it on; JSON.stringify writes it as a lone \ud83d
 // escape, which the Rust side refuses together with the whole call. Sent as U+FFFD, like String.prototype.toWellFormed()
 // (done on the JSON text: object keys are covered too, and no copy of the arguments is needed).
 const wellFormed=s=>/\\ud[89a-f]/i.test(s)?s.replace(/\\(?:ud[89ab][0-9a-f]{2}\\ud[c-f][0-9a-f]{2}|(ud[89a-f][0-9a-f]{2})|[^])/gi,(m,lone)=>lone?'\\ufffd':m):s;
 const encode=v=>wellFormed(codec.encode(v));
 const ipcRenderer={
  invoke(ch,...args){
   let enc;try{enc=encode(args);}catch(e){return Promise.reject(e);}
   const t0=performance.now(),st=window.__pennyIpcStats||(window.__pennyIpcStats={});
   const done=s=>{const x=st[ch]||(st[ch]={n:0,ms:0,max:0,bytes:0,first:Math.round(t0)});const d=performance.now()-t0;x.n++;x.ms+=d;if(d>x.max)x.max=d;x.bytes+=(typeof s==='string'?s.length:0);};
   return tauriInvoke('penny_invoke',{ch,args:enc}).then(s=>{done(s);return typeof s==='string'?codec.decode(s):codec.dec(s);},e=>{done('');throw toError(e);});
  },
  send(ch,...args){
   let enc;try{enc=encode(args);}catch(e){console.error('[penny shim] send '+ch,e);return;}
   tauriInvoke('penny_send',{ch,args:enc}).catch(e=>console.error('[penny shim] send '+ch,e));
  },
  sendSync(ch,...args){
   const x=new XMLHttpRequest();
   x.open('POST','http://pennysync.localhost/'+encodeURIComponent(ch),false);
   x.setRequestHeader('X-Penny-Win',String(P.win));
   x.send(encode(args));
   if(x.status!==200)throw new Error('sendSync '+ch+' failed: '+x.status);
   return x.responseText===''||x.responseText==null?undefined:codec.decode(x.responseText);
  },
  on(ch,fn){subscribe();let l=listeners.get(ch);if(!l)listeners.set(ch,l=[]);l.push({fn,orig:fn});return ipcRenderer;},
  once(ch,fn){const w=(...a)=>{ipcRenderer.removeListener(ch,fn);return fn(...a);};subscribe();let l=listeners.get(ch);if(!l)listeners.set(ch,l=[]);l.push({fn:w,orig:fn});return ipcRenderer;},
  removeListener(ch,fn){const l=listeners.get(ch);if(!l)return ipcRenderer;const i=l.findIndex(x=>x.orig===fn);if(i>=0)l.splice(i,1);if(!l.length)listeners.delete(ch);return ipcRenderer;},
  removeAllListeners(ch){if(ch===undefined)listeners.clear();else listeners.delete(ch);return ipcRenderer;},
  listenerCount(ch){const l=listeners.get(ch);return l?l.length:0;}
 };
 ipcRenderer.addListener=ipcRenderer.on;ipcRenderer.off=ipcRenderer.removeListener;
 event.sender=ipcRenderer;
 // Uncaught page errors go to the error list (error-log.cjs got them from Electron's console-message)
 {const rec=(kind,message,at)=>{if(message&&!/ResizeObserver loop/.test(message))ipcRenderer.send('errors:record',{kind,message:message.replace(/^Uncaught /,'')+(at||'')});};
  const where=s=>{const m=/https?:\/\/tauri\.localhost\/([^\s):?]+)[^\s):]*:(\d+)/.exec(s||'');return m?' ('+m[1]+':'+m[2]+')':'';};
  window.addEventListener('error',e=>{if(!e.message)return;setTimeout(()=>{if(!e.defaultPrevented)rec('error',e.message,where(e.filename+':'+e.lineno));},0);});
  window.addEventListener('unhandledrejection',e=>{setTimeout(()=>{if(e.defaultPrevented)return;const r=e.reason,err=r&&typeof r==='object'&&typeof r.message==='string';rec('rejection',err?(r.name||'Error')+': '+r.message:String(r),where(err?r.stack:''));},0);});}
 // First start after an update from the Electron edition: its localStorage (profile_import.rs), before any page script. Keys
 // this edition already has stay. Every page loaded meanwhile does the same, so none starts with half of it.
 if(P.oldStorage&&location.host==='tauri.localhost')try{
  const old=ipcRenderer.sendSync('__win:page-storage');let n=0,failed=0;
  // The user's own lists are merged: what this edition has stays, what only the old one has is added
  const LISTS={'desktop.scripts.v1':'id','desktop.screener.saved.v1':'screenId','desk.drawPresets.v1':'id','desktop.judge.aiHistory':'id','desktop.symbolTagCatalog.v1':'','desktop.symbolTags.v1':null,'desktop.ai.history.v1':null};
  const merge=(k,now,was)=>{let a,b;try{a=JSON.parse(now);b=JSON.parse(was);}catch(_){return now;}
   const by=LISTS[k];if(!a||!b||typeof a!=='object'||typeof b!=='object'||Array.isArray(a)!==Array.isArray(b)||Array.isArray(a)!==(by!==null))return now;
   if(by===null){const add=Object.keys(b).filter(x=>!Object.hasOwn(a,x));return add.length?JSON.stringify({...a,...Object.fromEntries(add.map(x=>[x,b[x]]))}):now;}
   const id=x=>by&&x&&x[by]?String(x[by]):JSON.stringify(x),have=new Set(a.map(id)),add=b.filter(x=>!have.has(id(x)));return add.length?JSON.stringify([...a,...add]):now;};
  if(old){for(const k of Object.keys(old)){const now=localStorage.getItem(k),v=now===null?old[k]:Object.hasOwn(LISTS,k)?merge(k,now,old[k]):now;if(v!==now)try{localStorage.setItem(k,v);n++;}catch(_){failed++;}}
   if(failed)console.error('[penny shim] old page storage: '+failed+' keys did not fit');
   ipcRenderer.sendSync('__win:page-storage-done',n);}
 }catch(e){console.error('[penny shim] old page storage',e);}
 subscribe();   // subscribe right away so early events are not missed

 // ---- fake electron ----
 let zoom=1;
 const webFrame={
  setZoomFactor(f){zoom=Number(f)||1;const apply=()=>{if(document.documentElement)document.documentElement.style.zoom=String(zoom);};if(document.documentElement)apply();else document.addEventListener('DOMContentLoaded',apply,{once:true});},
  getZoomFactor(){return zoom;},
  setZoomLevel(l){webFrame.setZoomFactor(Math.pow(1.2,l));},
  getZoomLevel(){return Math.log(zoom)/Math.log(1.2);}
 };
 // A File's path: the page posts the object, the host reads its path (mods/page_ui.rs). '' when it has none.
 let fileNo=0;
 const webUtils={getPathForFile(file){
  const wv=window.chrome&&window.chrome.webview;
  if(!(file instanceof File)||!wv||!wv.postMessageWithAdditionalObjects)return'';
  const id=String(++fileNo);
  try{wv.postMessageWithAdditionalObjects('pennyFile:'+id,[file]);/* a string: wry's handler fails on anything else, and then ours is not called */return ipcRenderer.sendSync('__win:file-path',id)||'';}catch(e){console.error('[penny shim] file path',e);return'';}
 }};
 // WebView2 ignores window.resizeTo in an app window
 window.resizeTo=(w,h)=>{tauriInvoke('penny_win',{op:'resizeTo',width:+w,height:+h}).catch(()=>{});};
 const contextBridge={exposeInMainWorld(name,api){const cur=window[name];if(cur&&typeof cur==='object'&&api&&typeof api==='object')Object.assign(cur,api);else window[name]=api;}};
 const electron={contextBridge,ipcRenderer,webFrame,webUtils};
 const fakeProcess={platform:'win32',env:{},versions:{electron:'44.5.1',chrome:'',node:''},argv:[],type:'renderer',arch:'x64',pid:0,cwd:()=>'/'};
 window.__pennyRunPreload=function(fn){
  const req=name=>{if(name==='electron'||name==='node:electron')return electron;throw new Error("Cannot find module '"+name+"' in preload");};
  const module={exports:{}};
  return fn(req,fakeProcess,module,module.exports);
 };

 // ---- penny-module:// frames (stage 10): WebView2 serves a custom scheme as http://penny-module.localhost/<host>/... ----
 {
  const PM='penny-module://';
  const mapModuleUrl=u=>{const s=String(u);return s.slice(0,PM.length).toLowerCase()===PM?'http://penny-module.localhost/'+s.slice(PM.length):s;};
  window.__pennyModuleUrl=mapModuleUrl;
  const F=typeof HTMLIFrameElement!=='undefined'&&HTMLIFrameElement.prototype;
  if(F){
   const d=Object.getOwnPropertyDescriptor(F,'src');
   if(d&&d.set)Object.defineProperty(F,'src',{configurable:true,enumerable:d.enumerable,get:d.get,set(v){d.set.call(this,mapModuleUrl(v));}});
   const sa=Element.prototype.setAttribute;
   Element.prototype.setAttribute=function(n,v){if(this instanceof HTMLIFrameElement&&String(n).toLowerCase()==='src')v=mapModuleUrl(v);return sa.call(this,n,v);};
  }
 }

 // ---- win.eval ----
 window.__pennyEval=async function(id,code){
  let msg;
  try{
   let v=(0,eval)(code);
   if(v&&typeof v.then==='function')v=await v;
   msg={id,ok:true,value:encode(v)};
  }catch(e){
   const x=e instanceof Error?e:new Error(String(e));
   msg={id,ok:false,error:{message:x.message,code:x.code}};
  }
  try{await tauriInvoke('penny_eval_result',msg);}catch(e){console.error('[penny shim] eval result',e);}
 };

 // ---- window ops / caption buttons ----
 const winOp=op=>tauriInvoke('penny_win',{op}).catch(e=>console.error('[penny shim] penny_win '+op,e));
 let overlayEl=null;
 const ICON={
  minimize:'<svg width="10" height="10" viewBox="0 0 10 10"><path d="M0 5h10" stroke="currentColor" stroke-width="1" fill="none"/></svg>',
  maximize:'<svg width="10" height="10" viewBox="0 0 10 10"><rect x=".5" y=".5" width="9" height="9" stroke="currentColor" stroke-width="1" fill="none"/></svg>',
  restore:'<svg width="10" height="10" viewBox="0 0 10 10"><path d="M2.5 2.5V.5h7v7h-2M.5 2.5h7v7h-7z" stroke="currentColor" stroke-width="1" fill="none"/></svg>',
  close:'<svg width="10" height="10" viewBox="0 0 10 10"><path d="M0 0l10 10M10 0L0 10" stroke="currentColor" stroke-width="1" fill="none"/></svg>'
 };
 const isMax=()=>window.outerWidth>=screen.availWidth-1&&window.outerHeight>=screen.availHeight-1;   // no maximize query command: infer from size
 function syncMax(){if(!overlayEl)return;const ko=/^ko/i.test(document.documentElement?.lang||navigator.language);for(const [op,a,b] of [['minimize','최소화','Minimize'],['toggleMaximize',isMax()?'이전 크기로 복원':'최대화',isMax()?'Restore':'Maximize'],['close','닫기','Close']])overlayEl.querySelector('[data-op='+op+']')?.setAttribute('aria-label',ko?a:b);const b=overlayEl.querySelector('[data-op=toggleMaximize]');if(b)b.innerHTML=isMax()?ICON.restore:ICON.maximize;overlayEl.style.display=document.fullscreenElement?'none':'flex';}
 function applyOverlay(){
  const o=P.overlay;
  if(!o){if(overlayEl){overlayEl.remove();overlayEl=null;}return;}
  // 4.0.14 (user): the light style follows the page itself (html[data-style=light]); the host's repaint did not always reach the page,
  // which left a dark block of window buttons on the light title bar. Same colours as window_style.rs LIGHT.
  const light=document.documentElement?.dataset.style==='light';
  const h=Math.max(20,Number(o.height)||31),color=light?'#f9f5ec':(o.color||'#181818'),sym=light?'#524e43':(o.symbolColor||'#c1c1c1');
  if(!overlayEl){
   const root=document.createElement('div');root.id='pennyCaption';
   root.innerHTML='<style>#pennyCaption{position:fixed;top:0;right:0;z-index:2147483647;display:flex;pointer-events:none;-webkit-app-region:no-drag;user-select:none}'+
    '#pennyCaption button{pointer-events:auto;width:46px;border:0;margin:0;padding:0;display:flex;align-items:center;justify-content:center;background:var(--pc-bg);color:var(--pc-fg);cursor:default;outline:0;-webkit-app-region:no-drag;font:inherit}'+
    '#pennyCaption button:hover{background:color-mix(in srgb,var(--pc-fg) 14%,var(--pc-bg))}'+
    '#pennyCaption button[data-op=close]:hover{background:#c42b1c;color:#fff}</style>'+
    '<button data-op="minimize" tabindex="-1" aria-label="Minimize">'+ICON.minimize+'</button>'+
    '<button data-op="toggleMaximize" tabindex="-1" aria-label="Maximize"></button>'+
    '<button data-op="close" tabindex="-1" aria-label="Close">'+ICON.close+'</button>';
   root.addEventListener('mousedown',e=>{e.stopPropagation();},true);
   root.addEventListener('click',e=>{const b=e.target.closest&&e.target.closest('button');if(b){e.stopPropagation();winOp(b.dataset.op);}});
   overlayEl=root;
   window.addEventListener('resize',syncMax);
   new MutationObserver(applyOverlay).observe(document.documentElement,{attributes:true,attributeFilter:['data-style']});
   document.addEventListener('fullscreenchange',syncMax);
  }
  overlayEl.style.setProperty('--pc-bg',color);overlayEl.style.setProperty('--pc-fg',sym);overlayEl.style.height=h+'px';
  if(!overlayEl.isConnected)(document.documentElement||document.body).appendChild(overlayEl);
  syncMax();
 }
 window.__pennySetOverlay=function(o){P.overlay=o||null;if(document.readyState==='loading')return;applyOverlay();};   // before DOMContentLoaded the stored value is used
 document.addEventListener('DOMContentLoaded',applyOverlay,{once:true});
 // Layout: the app already reserves the button area itself (headers use padding-right:150px; it never reads windowControlsOverlay
 // or env(titlebar-area-*)), so no CSS variables are injected. navigator.windowControlsOverlay is not emulated.

 // ---- window drag (-webkit-app-region is not supported by Tauri) ----
 const INTERACTIVE=/^(A|BUTTON|INPUT|SELECT|TEXTAREA|LABEL|SUMMARY|OPTION|VIDEO|AUDIO|IFRAME|CANVAS)$/;
 const cache=new WeakMap();   // element -> {r:'drag'|'no-drag'|'', t}
 const TTL=1000;
 function regionOf(el,now){
  const c=cache.get(el);if(c&&now-c.t<TTL)return c.r;
  const cs=getComputedStyle(el);
  const r=String(cs.getPropertyValue('-webkit-app-region')||cs.appRegion||'').trim();
  const v=r==='drag'||r==='no-drag'?r:'';
  cache.set(el,{r:v,t:now});return v;
 }
 function dragTarget(t){
  const now=Date.now();
  for(let el=t instanceof Element?t:t&&t.parentElement;el&&el.nodeType===1;el=el.parentElement){
   if(INTERACTIVE.test(el.tagName)||el.isContentEditable||el.getAttribute('role')==='button')return false;
   if(el.id==='pennyCaption')return false;
   const r=regionOf(el,now);
   if(r==='no-drag')return false;
   if(r==='drag')return true;
  }
  return false;
 }
 document.addEventListener('mousedown',e=>{
  if(e.button!==0||e.defaultPrevented)return;
  if(!dragTarget(e.target))return;
  // A native drag swallows the mouseup/dblclick, so a double click is detected here (detail===2) instead of via dblclick.
  if(e.detail===2)winOp('toggleMaximize');else if(e.detail<=1)winOp('startDrag');
 },true);
})();
