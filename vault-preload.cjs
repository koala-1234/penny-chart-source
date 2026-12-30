// Preload of the start-up unlock window (renderer/vault.html). It only exposes what that page needs.
const { contextBridge, ipcRenderer } = require('electron');
contextBridge.exposeInMainWorld('vaultBridge', {
  status: () => ipcRenderer.invoke('vault:status'),
  unlock: passphrase => ipcRenderer.invoke('vault:unlock', { passphrase }),
  skip: () => ipcRenderer.invoke('vault:skip'),
  reset: () => ipcRenderer.invoke('vault:reset'),
  quit: () => ipcRenderer.invoke('vault:quit')
});
