// Tagged JSON for IPC between the webview, the Rust host and the Node sidecar. Keeps what Electron's structured clone kept
// and plain JSON loses: bytes, dates, undefined, NaN/Infinity, -0, Map, Set, BigInt, Error. Same file runs in Node and in the webview.
// Tags are one-key objects whose key starts with '$'; a real object with such a single key is wrapped in {"$o":...}.
(function(root){
 const B64=typeof Buffer!=='undefined';
 const toB64=u8=>{if(B64)return Buffer.from(u8.buffer,u8.byteOffset,u8.byteLength).toString('base64');let s='';for(let i=0;i<u8.length;i+=0x8000)s+=String.fromCharCode.apply(null,u8.subarray(i,i+0x8000));return btoa(s);};
 const fromB64=s=>{if(B64){const b=Buffer.from(s,'base64');return new Uint8Array(b.buffer,b.byteOffset,b.byteLength);}const bin=atob(s),u=new Uint8Array(bin.length);for(let i=0;i<bin.length;i++)u[i]=bin.charCodeAt(i);return u;};
 const TAGS=new Set(['$u','$d','$n','$x','$e','$m','$s','$b','$o','$a']);
 function enc(v,seen){
  if(v===undefined)return {$x:1};
  if(v===null||typeof v==='boolean'||typeof v==='string')return v;
  if(typeof v==='number'){if(Number.isNaN(v))return {$n:'NaN'};if(v===Infinity)return {$n:'Inf'};if(v===-Infinity)return {$n:'-Inf'};if(Object.is(v,-0))return {$n:'-0'};return v;}
  if(typeof v==='bigint')return {$b:v.toString()};
  if(typeof v==='function'||typeof v==='symbol')return {$x:1};
  if(seen.has(v))throw new TypeError('codec: circular structure');
  seen.add(v);try{
   if(ArrayBuffer.isView(v)){const u=new Uint8Array(v.buffer,v.byteOffset,v.byteLength);return v instanceof Uint8Array||(B64&&Buffer.isBuffer(v))?{$u:toB64(u)}:{$a:[v.constructor.name,toB64(u)]};}
   if(v instanceof ArrayBuffer)return {$a:['ArrayBuffer',toB64(new Uint8Array(v))]};
   if(v instanceof Date)return {$d:v.getTime()};
   if(v instanceof Error)return {$e:{name:v.name,message:v.message,code:v.code,stack:v.stack}};
   if(v instanceof Map)return {$m:[...v].map(([k,x])=>[enc(k,seen),enc(x,seen)])};
   if(v instanceof Set)return {$s:[...v].map(x=>enc(x,seen))};
   if(Array.isArray(v))return v.map(x=>enc(x,seen));
   const o={};for(const k of Object.keys(v)){const x=v[k];if(x===undefined||typeof x==='function'||typeof x==='symbol')continue;o[k]=enc(x,seen);}
   const keys=Object.keys(o);return keys.length===1&&TAGS.has(keys[0])?{$o:o}:o;
  }finally{seen.delete(v);}
 }
 function dec(v){
  if(v===null||typeof v!=='object')return v;
  if(Array.isArray(v))return v.map(dec);
  const keys=Object.keys(v);
  if(keys.length===1&&TAGS.has(keys[0])){const k=keys[0],x=v[k];
   switch(k){
    case '$x':return undefined;
    case '$n':return x==='NaN'?NaN:x==='Inf'?Infinity:x==='-Inf'?-Infinity:-0;
    case '$b':return BigInt(x);
    case '$u':{const u=fromB64(x);return B64?Buffer.from(u.buffer,u.byteOffset,u.byteLength):u;}
    case '$a':{const u=fromB64(x[1]),buf=u.buffer.slice(u.byteOffset,u.byteOffset+u.byteLength);if(x[0]==='ArrayBuffer')return buf;const C=(typeof globalThis!=='undefined'&&globalThis[x[0]])||Uint8Array;return new C(buf);}
    case '$d':return new Date(x);
    case '$e':{const e=new Error(x.message);e.name=x.name||'Error';if(x.code!==undefined)e.code=x.code;if(x.stack)e.stack=x.stack;return e;}
    case '$m':return new Map(x.map(([a,b])=>[dec(a),dec(b)]));
    case '$s':return new Set(x.map(dec));
    case '$o':{const o={};for(const kk of Object.keys(x))o[kk]=dec(x[kk]);return o;}
   }}
  const o={};for(const k of keys)o[k]=dec(v[k]);return o;
 }
 const api={encode:v=>JSON.stringify(enc(v,new Set())),decode:s=>dec(JSON.parse(s)),enc:v=>enc(v,new Set()),dec};
 if(typeof module!=='undefined'&&module.exports)module.exports=api;else root.__pennyCodec=api;
})(typeof globalThis!=='undefined'?globalThis:this);
