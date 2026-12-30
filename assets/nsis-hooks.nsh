; Penny Chart additions to the Tauri NSIS installer (bundle > windows > nsis > installerHooks, set by
; rust-host/stage-pack-nonode.cjs). The Electron build's own script is installer.nsh; nothing of it is used here.
;
; Uninstall with "delete the application data" ticked: the template removes only the webview data (<identifier> folders).
; Settings, API connections, journals and the chart data in its default place are in %APPDATA%\penny-chart-rust, so that
; folder goes too. Never on an update. A chart folder the user chose elsewhere is not touched, not even through a
; junction inside that folder: "rd /s" removes the link only, while NSIS's own RMDir /r empties the folder behind it.
!ifndef PENNY_ROAMING
  !define PENNY_ROAMING "$APPDATA"
!endif
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    Push $0
    Push $1
    nsExec::Exec '"$SYSDIR\cmd.exe" /d /c rd /s /q "${PENNY_ROAMING}\penny-chart-rust"'
    Pop $0
    ; unfinished copies of a first-run import (profile_import.rs)
    ClearErrors
    FindFirst $0 $1 "${PENNY_ROAMING}\penny-chart-rust.import-*"
    ${DoUntil} ${Errors}
      RMDir /r "${PENNY_ROAMING}\$1"
      FindNext $0 $1
    ${Loop}
    FindClose $0
    ClearErrors
    Pop $1
    Pop $0
  ${EndIf}
!macroend

; In-app updates. The Electron editions and this one start the installer with "/S --updated --force-run" and quit. Tauri's
; own switches are /UPDATE and /R, so: wait for the app to finish its quit work (the template would end it at once, in the
; middle of saving), then start the new version.
!macro NSIS_HOOK_PREINSTALL
  Push $0
  Push $1
  ClearErrors
  ${GetOptions} $CMDLINE "--force-run" $0
  ${IfNot} ${Errors}
    ${For} $1 1 40
      nsis_tauri_utils::FindProcess "${MAINBINARYNAME}.exe"
      Pop $0
      ${If} $0 <> 0
        ${ExitFor}
      ${EndIf}
      Sleep 500
    ${Next}
  ${EndIf}
  ClearErrors
  Pop $1
  Pop $0
!macroend
!macro NSIS_HOOK_POSTINSTALL
  Push $0
  ClearErrors
  ${GetOptions} $CMDLINE "--force-run" $0
  ${IfNot} ${Errors}
    nsis_tauri_utils::RunAsUser "$INSTDIR\${MAINBINARYNAME}.exe" "--after-update"
  ${EndIf}
  ClearErrors
  Pop $0
!macroend
