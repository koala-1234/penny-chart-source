; Only a fresh installation chooses a chart folder. Updates keep user data intact.
LangString PennyStorageTitle 1042 "차트 저장 폴더"
LangString PennyStorageTitle 1033 "Chart data folder"
LangString PennyStorageSub 1042 "내려받을 차트 시세를 저장할 위치를 선택하세요."
LangString PennyStorageSub 1033 "Choose where downloaded chart prices will be stored."
LangString PennyStorageBrowse 1042 "폴더 선택..."
LangString PennyStorageBrowse 1033 "Browse..."
LangString PennyStorageNote 1042 "차트 자료는 용량이 커질 수 있습니다. 여유 공간이 있는 드라이브를 선택하세요.$\r$\n설정과 지표는 앱 사용자 폴더에 보관됩니다. 나중에 옵션 > 데이터에서 위치를 바꿀 수 있습니다."
LangString PennyStorageNote 1033 "Chart history can grow large. Choose a drive with enough free space.$\r$\nSettings and indicators stay in the app user folder. You can change this folder in Options > Data."
LangString PennyStorageError 1042 "사용할 수 있는 저장 폴더를 선택하세요."
LangString PennyStorageError 1033 "Choose an available absolute folder path."
!macro PennyStoragePage
  Var pennyChartInput
  Var pennyChartRoot
  Var pennyChartProfile
  Var pennyChartFresh
  Page custom PennyStorageCreate PennyStorageLeave
  Function PennyStorageCreate
    StrCpy $pennyChartFresh 0
    ${If} ${Silent}
      Abort
    ${EndIf}
    ${If} ${isUpdated}
      Abort
    ${EndIf}
    ; Manual upgrades also have an existing registration, even without --updated.
    ReadRegStr $0 HKCU "${INSTALL_REGISTRY_KEY}" InstallLocation
    ${If} $0 != ""
      Abort
    ${EndIf}
    ReadRegStr $0 HKLM "${INSTALL_REGISTRY_KEY}" InstallLocation
    ${If} $0 != ""
      Abort
    ${EndIf}
    SetShellVarContext current
    StrCpy $pennyChartProfile "$APPDATA\penny-chart-rust"
    ${If} $pennyChartRoot == ""
      StrCpy $pennyChartRoot "$LOCALAPPDATA\PennyChartRust\ChartData"
    ${EndIf}
    ${If} $installMode == "all"
      SetShellVarContext all
    ${EndIf}
    ; Reinstalling with retained preferences uses the previous location.
    ${If} ${FileExists} "$pennyChartProfile\history-location.json"
      Abort
    ${EndIf}
    ${If} ${FileExists} "$pennyChartProfile\settings.json"
      Abort
    ${EndIf}
    ${If} ${FileExists} "$pennyChartProfile\chart-history-v1\*.*"
      Abort
    ${EndIf}
    StrCpy $pennyChartFresh 1
    !insertmacro MUI_HEADER_TEXT "$(PennyStorageTitle)" "$(PennyStorageSub)"
    nsDialogs::Create 1018
    Pop $0
    ${If} $0 == error
      Abort
    ${EndIf}
    ${NSD_CreateLabel} 0 8u 100% 20u "$(PennyStorageSub)"
    Pop $0
    ${NSD_CreateDirRequest} 0 34u 75% 14u "$pennyChartRoot"
    Pop $pennyChartInput
    ${NSD_CreateBrowseButton} 78% 33u 22% 16u "$(PennyStorageBrowse)"
    Pop $0
    ${NSD_OnClick} $0 PennyStorageBrowse
    ${NSD_CreateLabel} 0 62u 100% 60u "$(PennyStorageNote)"
    Pop $0
    nsDialogs::Show
  FunctionEnd
  Function PennyStorageBrowse
    Pop $0
    ${NSD_GetText} $pennyChartInput $pennyChartRoot
    nsDialogs::SelectFolderDialog "$(PennyStorageTitle)" "$pennyChartRoot"
    Pop $0
    ${If} $0 != error
      ${NSD_SetText} $pennyChartInput $0
    ${EndIf}
  FunctionEnd
  Function PennyStorageLeave
    ${NSD_GetText} $pennyChartInput $pennyChartRoot
    System::Call 'shlwapi::PathIsRelativeW(w "$pennyChartRoot") i.r0'
    ${If} $0 != 0
      MessageBox MB_OK|MB_ICONEXCLAMATION "$(PennyStorageError)"
      Abort
    ${EndIf}
    ClearErrors
    CreateDirectory "$pennyChartRoot"
    ${If} ${Errors}
      MessageBox MB_OK|MB_ICONEXCLAMATION "$(PennyStorageError)"
      Abort
    ${EndIf}
  FunctionEnd
!macroend
!macro PennyStorageInstall
  ${If} $pennyChartFresh == 1
    ${If} $pennyChartRoot != ""
      ; A UTF-16 handoff avoids JSON escaping and preserves Korean folder names.
      CreateDirectory "$pennyChartProfile"
      ${IfNot} ${FileExists} "$pennyChartProfile\history-location.json"
        FileOpen $0 "$pennyChartProfile\history-location.choice" w
        FileWriteUTF16LE /BOM $0 "$pennyChartRoot"
        FileClose $0
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend
