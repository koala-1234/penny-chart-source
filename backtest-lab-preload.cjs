// Preload of the backtest lab window: only what it uses (stored daily bars, stock lists, open a chart in the main window).
const {contextBridge,ipcRenderer}=require('electron');
contextBridge.exposeInMainWorld('tossDesk',{
 getAppPreferences:()=>ipcRenderer.invoke('app:preferences'),onAppPreferences:cb=>{const fn=(_e,p)=>cb(p);ipcRenderer.on('preferences:changed',fn);return ()=>ipcRenderer.removeListener('preferences:changed',fn);},
 getCachedHistory:p=>ipcRenderer.invoke('market:stored-history',p),   // 3.2.84: stored bars also in mock mode

 historyCoverage:p=>ipcRenderer.invoke('history:coverage',p),
 getHistoryPacks:()=>ipcRenderer.invoke('market:history-packs'),
});
contextBridge.exposeInMainWorld('backtestLab',{
 context:()=>ipcRenderer.invoke('backtest-lab:context'),
 chart:p=>ipcRenderer.invoke('backtest-lab:chart',p),
 onApply:cb=>{ipcRenderer.removeAllListeners('backtest-lab:apply');ipcRenderer.on('backtest-lab:apply',(_e,p)=>cb(p));},
});
