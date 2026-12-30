!include "${PROJECT_DIR}\assets\storage-setup.nsh"
; The welcome / finish sidebar is scaled to the control height with its aspect ratio kept (default FitControl stretches it sideways).
!macro customHeader
  !define /IfNDef MUI_WELCOMEFINISHPAGE_BITMAP_STRETCH AspectFitHeight
  !define /IfNDef MUI_UNWELCOMEFINISHPAGE_BITMAP_STRETCH AspectFitHeight
  ; Show the step list on the install page so a failure can be read on screen (the template sets nevershow).
  ShowInstDetails show
!macroend
; Welcome page uses the app's existing icon and branded sidebar.
!macro customWelcomePage
  !define MUI_WELCOMEPAGE_TITLE "$(PennyWelcomeTitle)"
  !define MUI_WELCOMEPAGE_TEXT "$(PennyWelcomeText)"
  !insertmacro MUI_PAGE_WELCOME
!macroend
; Options page (after the install folder): desktop icon + taskbar pin question. Skipped for silent installs / auto-updates.
!macro customPageAfterChangeDir
  !include nsDialogs.nsh
  !insertmacro PennyStoragePage
  Var pennyModeBox
  Var pennyStartMode
  Var pennyLanguageBox
  Var pennyStyleBox
  Var pennyUiLanguage
  Var pennyUiStyle
  Var pennySetupId
  Var pennyDeskBox
  Var pennyPinBox
  Var pennyDeskWant
  Var pennyPinWant
  Var pennyHasData
  Page custom PennyOptionsCreate PennyOptionsLeave
  Function PennyOptionsCreate
    ${If} ${Silent}
      Abort
    ${EndIf}
    ; Reinstall / update over existing data: no language, style or workspace choice here (the app's options change them).
    StrCpy $pennyHasData 0
    ${If} ${FileExists} "$APPDATA\penny-chart-rust\app-preferences.json"
    ${OrIf} ${FileExists} "$APPDATA\penny-chart-rust\settings.json"
    ${OrIf} ${FileExists} "$APPDATA\penny-chart-rust\desktop-layout.json"
    ${OrIf} ${FileExists} "$APPDATA\penny-chart-rust\layout.json"
      StrCpy $pennyHasData 1
    ${EndIf}
    !insertmacro MUI_HEADER_TEXT "$(PennyOptTitle)" "$(PennyOptSub)"
    nsDialogs::Create 1018
    Pop $0
    ${If} $0 == error
      Abort
    ${EndIf}
    ${NSD_CreateCheckbox} 0 10u 100% 12u "$(PennyOptDesktop)"
    Pop $pennyDeskBox
    ${NSD_Check} $pennyDeskBox
    ${NSD_CreateCheckbox} 0 30u 100% 12u "$(PennyOptPin)"
    Pop $pennyPinBox
    ${NSD_Check} $pennyPinBox
    ${NSD_CreateLabel} 0 54u 100% 30u "$(PennyOptNote)"
    Pop $0
    ${If} $pennyHasData == 1
    ${NSD_CreateLabel} 0 94u 100% 24u "$(PennyKeepPrefs)"
    Pop $0
    ${Else}
    ${NSD_CreateLabel} 0 94u 40% 12u "Language / 언어"
    Pop $0
    ${NSD_CreateDropList} 44% 90u 56% 50u ""
    Pop $pennyLanguageBox
    ${NSD_CB_AddString} $pennyLanguageBox "한국어"
    ${NSD_CB_AddString} $pennyLanguageBox "English"
    ${NSD_CB_SelectString} $pennyLanguageBox "한국어"
    ${NSD_CreateLabel} 0 122u 40% 12u "Appearance / 스타일"
    Pop $0
    ${NSD_CreateDropList} 44% 118u 56% 50u ""
    Pop $pennyStyleBox
    ${NSD_CB_AddString} $pennyStyleBox "Dark / 다크 모드"
    EnableWindow $pennyStyleBox 0
    ${NSD_CreateLabel} 0 136u 100% 10u "Light mode: under development / 일반 모드: 개발 중"
    Pop $0
    ${NSD_CB_SelectString} $pennyStyleBox "Dark / 다크 모드"
    ${NSD_CreateLabel} 0 150u 40% 12u "Workspace / 시작 구성"
    Pop $0
    ${NSD_CreateDropList} 44% 146u 56% 50u ""
    Pop $pennyModeBox
    ${NSD_CB_AddString} $pennyModeBox "Basic / 기본 시작"
    ${NSD_CB_AddString} $pennyModeBox "Starter / 추천 구성"
    ${NSD_CB_SelectString} $pennyModeBox "Basic / 기본 시작"
    ${EndIf}
    nsDialogs::Show
  FunctionEnd
  Function PennyOptionsLeave
    ${If} $pennyHasData != 1
    ${NSD_GetText} $pennyModeBox $pennyStartMode
    ${NSD_GetText} $pennyLanguageBox $pennyUiLanguage
    ${NSD_GetText} $pennyStyleBox $pennyUiStyle
    ${EndIf}
    ${NSD_GetState} $pennyDeskBox $pennyDeskWant
    ${NSD_GetState} $pennyPinBox $pennyPinWant
  FunctionEnd
!macroend
LangString PennyKeepPrefs 1042 "기존 설정을 그대로 씁니다. 언어·화면 스타일은 앱의 옵션에서 바꿀 수 있습니다."
LangString PennyKeepPrefs 1033 "Your existing settings are kept. Change language and appearance in the app's options."
LangString PennyOptTitle 1042 "설치 옵션"
LangString PennyOptTitle 1033 "Install options"
LangString PennyOptSub 1042 "바로가기를 어떻게 둘지 골라 주세요."
LangString PennyOptSub 1033 "Choose how to place shortcuts."
LangString PennyOptDesktop 1042 "바탕화면에 아이콘 만들기"
LangString PennyOptDesktop 1033 "Create a desktop icon"
LangString PennyOptPin 1042 "작업 표시줄에 고정하기"
LangString PennyOptPin 1033 "Pin to the taskbar"
LangString PennyOptNote 1042 "설치가 끝나면 Penny Chart가 자동으로 실행됩니다.$\r$\nWindows 정책상 설치 프로그램이 작업 표시줄에 직접 고정할 수 없어, 실행 후 안내 창이 한 번 뜹니다."
LangString PennyOptNote 1033 "Penny Chart starts automatically when setup finishes.$\r$\nWindows does not let installers pin directly, so a short guide appears once the app is running."
LangString PennyPinHow 1042 "작업 표시줄에 고정하려면:$\r$\n작업 표시줄에 떠 있는 Penny Chart 아이콘을 마우스 오른쪽 버튼으로 눌러 [작업 표시줄에 고정]을 선택하세요."
LangString PennyPinHow 1033 "To pin to the taskbar:$\r$\nRight-click the Penny Chart icon on the taskbar and choose [Pin to taskbar]."
LangString PennyWelcomeTitle 1042 "Penny Chart 설치"
LangString PennyWelcomeTitle 1033 "Welcome to Penny Chart"
LangString PennyWelcomeText 1042 "차트와 투자를 위한 나만의 작업 공간.$\r$\n$\r$\n기존 설정과 북마크는 그대로 이어집니다.$\r$\n처음 시작하는 PC에는 관심종목 한 개로 가볍게 시작합니다.$\r$\n$\r$\n다음을 눌러 설치를 시작하세요."
LangString PennyWelcomeText 1033 "Your workspace for charts and investing.$\r$\n$\r$\nExisting preferences and bookmarks are kept.$\r$\nA new PC starts with a single bookmark.$\r$\n$\r$\nClick Next to begin."
!macro customFinishPage
  !insertmacro MUI_PAGE_FINISH
!macroend
!macro customInstall
  !insertmacro PennyStorageInstall
  ${If} $pennyDeskWant == 0
    Delete "$newDesktopLink"
  ${EndIf}
  ; existing data (reinstall / update): keep the saved choices; no new setup file
  Delete "$INSTDIR\resources\install-language.json"
  ${If} $pennyHasData != 1
  ${AndIfNot} ${Silent}
    ${If} $pennyUiLanguage == "English"
      StrCpy $pennyUiLanguage "en"
    ${Else}
      StrCpy $pennyUiLanguage "ko"
    ${EndIf}
    StrCpy $pennyUiStyle "dark"
    ${If} $pennyStartMode == "Starter / 추천 구성"
      StrCpy $pennyStartMode "starter"
    ${Else}
      StrCpy $pennyStartMode "basic"
    ${EndIf}
    System::Call 'kernel32::GetTickCount() i.r1'
    StrCpy $pennySetupId "$1-$HWNDPARENT"
    FileOpen $0 "$INSTDIR\resources\install-language.json" w
    FileWrite $0 '{$\"language$\":$\"$pennyUiLanguage$\",$\"style$\":$\"$pennyUiStyle$\",$\"uiSetupVersion$\":1,$\"startMode$\":$\"$pennyStartMode$\",$\"setupId$\":$\"$pennySetupId$\",$\"setupPin$\":false}'
    FileClose $0
  ${EndIf}
  ${IfNot} ${Silent}
    ${StdUtils.ExecShellAsUser} $0 "$launchLink" "open" ""
    ${If} $pennyPinWant == 1
      MessageBox MB_OK|MB_ICONINFORMATION "$(PennyPinHow)"
    ${EndIf}
  ${EndIf}
!macroend
; Uninstall (not an update): ask whether the saved settings, connections, AI conversations and chart data go too. Updates never touch them.
LangString PennyKeepDataAsk 1042 "저장된 설정, API 연결 정보, AI 대화 기록, 차트 자료도 함께 삭제할까요?$\r$\n$\r$\n[아니요]를 고르면 남겨 두었다가 다시 설치할 때 그대로 이어서 씁니다."
LangString PennyKeepDataAsk 1033 "Also delete saved settings, API connections, AI conversations and chart data?$\r$\n$\r$\nChoose No to keep them for the next install."
!macro customUnInstall
  ${ifNot} ${isUpdated}
    MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "$(PennyKeepDataAsk)" /SD IDNO IDNO pennySkipData
      RMDir /r "$APPDATA\penny-chart-rust"
    pennySkipData:
  ${endIf}
!macroend

; ---- Detailed install errors -------------------------------------------------------------
; Every step and failure is written to %TEMP%\PennyChart-install.log (UTF-16) and shown in the
; step list. Failures show what went wrong, the error code, the likely cause and what to do.
!include LogicLib.nsh
!include FileFunc.nsh
!define PENNY_LOG "$TEMP\PennyChartRust-install.log"
!macro PennyLog TEXT
  Push $9
  DetailPrint "${TEXT}"
  ClearErrors
  ${If} ${FileExists} "${PENNY_LOG}"
    FileOpen $9 "${PENNY_LOG}" a
    FileSeek $9 0 END
  ${Else}
    FileOpen $9 "${PENNY_LOG}" w
    FileWriteUTF16LE /BOM $9 ""
  ${EndIf}
  ${IfNot} ${Errors}
    FileWriteUTF16LE $9 "${TEXT}$\r$\n"
    FileClose $9
  ${EndIf}
  ClearErrors
  Pop $9
!macroend

!macro customInit
  Delete "${PENNY_LOG}"
  !insertmacro PennyLog "Penny Chart ${VERSION} setup started"
  !insertmacro PennyLog "Setup file: $EXEPATH"
  !insertmacro PennyLog "Install folder: $INSTDIR"
!macroend

; Old version's uninstaller returned an error (replaces electron-builder's one-line "uninstallFailed").
!macro PennyUninstallCheck
  ${If} ${Errors}
    !insertmacro PennyLog "Old version's uninstaller could not be started; continuing over the old files."
  ${ElseIf} $R0 != 0
    !insertmacro PennyLog "ERROR: removing the old version failed, uninstaller exit code $R0, folder $INSTDIR"
    MessageBox MB_OK|MB_ICONSTOP "$(PennyErrUninstall)" /SD IDOK
    SetErrorLevel 2
    Quit
  ${Else}
    !insertmacro PennyLog "Previous version: none, or removed."
  ${EndIf}
!macroend
!macro customUnInstallCheck
  !insertmacro PennyUninstallCheck
!macroend
!macro customUnInstallCheckCurrentUser
  !insertmacro PennyUninstallCheck
!macroend

; Running-app check: same steps as electron-builder's, with messages that say which program and what to do.
; Defining customCheckAppRunning makes the template skip getProcessInfo.nsh and its "Var pid", so declare it here.
; KILL_PROCESS uses $pid to leave this setup process alone.
Var pid
!macro customCheckAppRunning
  !insertmacro IS_POWERSHELL_AVAILABLE
  System::Call 'kernel32::GetCurrentProcessId() i.r9'
  StrCpy $pid $9
  ${if} 1 == 1
    ${if} ${isUpdated}
      Sleep 300
    ${endIf}
    !insertmacro FIND_PROCESS "${APP_EXECUTABLE_FILENAME}" $R0
    ${if} $R0 == 0
      !insertmacro PennyLog "${APP_EXECUTABLE_FILENAME} is running."
      ${if} ${isUpdated}
        Sleep 1000
        Goto pennyStop
      ${endIf}
      MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "$(PennyAppRunning)" /SD IDOK IDOK pennyStop
      !insertmacro PennyLog "Cancelled: the app was left running."
      Quit
      pennyStop:
      !insertmacro PennyLog "Closing ${APP_EXECUTABLE_FILENAME}..."
      !insertmacro KILL_PROCESS "${APP_EXECUTABLE_FILENAME}" 0
      Sleep 300
      StrCpy $R1 0
      pennyLoop:
        IntOp $R1 $R1 + 1
        !insertmacro FIND_PROCESS "${APP_EXECUTABLE_FILENAME}" $R0
        ${if} $R0 == 0
          Sleep 1000
          !insertmacro KILL_PROCESS "${APP_EXECUTABLE_FILENAME}" 1
          !insertmacro FIND_PROCESS "${APP_EXECUTABLE_FILENAME}" $R0
          ${if} $R0 == 0
            !insertmacro PennyLog "Waiting for ${APP_EXECUTABLE_FILENAME} to close (try $R1)."
            Sleep 2000
          ${else}
            Goto pennyClosed
          ${endIf}
        ${else}
          Goto pennyClosed
        ${endIf}
        ${if} $R1 > 1
          !insertmacro PennyLog "ERROR: ${APP_EXECUTABLE_FILENAME} could not be closed after $R1 tries."
          MessageBox MB_RETRYCANCEL|MB_ICONSTOP "$(PennyErrCannotClose)" /SD IDCANCEL IDRETRY pennyLoop
          !insertmacro PennyLog "Cancelled: the app could not be closed."
          Quit
        ${else}
          Goto pennyLoop
        ${endIf}
      pennyClosed:
      !insertmacro PennyLog "${APP_EXECUTABLE_FILENAME} closed."
    ${endIf}
  ${endIf}
!macroend

!ifndef BUILD_UNINSTALLER
; Any other abort inside the install step.
Function .onInstFailed
  !insertmacro PennyLog "ERROR: setup stopped before finishing. Folder $INSTDIR"
  MessageBox MB_OK|MB_ICONSTOP "$(PennyErrFailed)" /SD IDOK
FunctionEnd
Function .onInstSuccess
  !insertmacro PennyLog "Setup finished."
FunctionEnd
!endif

LangString PennyAppRunning 1042 "Penny Chart가 실행 중입니다 (${APP_EXECUTABLE_FILENAME}).$\r$\n$\r$\n[확인]을 누르면 Penny Chart를 닫고 설치를 계속합니다. 저장하지 않은 작업이 있으면 [취소]를 누르고 먼저 저장하세요."
LangString PennyAppRunning 1033 "Penny Chart is running (${APP_EXECUTABLE_FILENAME}).$\r$\n$\r$\nClick OK to close it and continue. If you have unsaved work, click Cancel and save it first."
LangString PennyErrCannotClose 1042 "설치 오류: Penny Chart를 닫지 못했습니다.$\r$\n$\r$\n실행 파일: ${APP_EXECUTABLE_FILENAME}$\r$\n설치 폴더: $INSTDIR$\r$\n$\r$\n흔한 원인$\r$\n- Penny Chart를 관리자 권한으로 실행해 두었습니다.$\r$\n- 작업 표시줄 오른쪽 트레이에 Penny Chart가 남아 있습니다.$\r$\n$\r$\n해결 방법$\r$\n1. 작업 관리자(Ctrl+Shift+Esc)에서 ${APP_EXECUTABLE_FILENAME}을 모두 [작업 끝내기] 합니다.$\r$\n2. [다시 시도]를 누릅니다. 계속 안 되면 PC를 다시 시작한 뒤 설치하세요.$\r$\n$\r$\n자세한 기록: ${PENNY_LOG}"
LangString PennyErrCannotClose 1033 "Setup error: Penny Chart could not be closed.$\r$\n$\r$\nProgram: ${APP_EXECUTABLE_FILENAME}$\r$\nInstall folder: $INSTDIR$\r$\n$\r$\nCommon causes$\r$\n- Penny Chart was started as administrator.$\r$\n- Penny Chart is still in the system tray.$\r$\n$\r$\nWhat to do$\r$\n1. In Task Manager (Ctrl+Shift+Esc), end every ${APP_EXECUTABLE_FILENAME}.$\r$\n2. Click Retry. If it still fails, restart the PC and run setup again.$\r$\n$\r$\nFull log: ${PENNY_LOG}"
LangString PennyErrUninstall 1042 "설치 오류: 이전 버전을 지우지 못했습니다 (오류 코드 $R0).$\r$\n$\r$\n설치 폴더: $INSTDIR$\r$\n$\r$\n흔한 원인$\r$\n- Penny Chart나 그 폴더의 파일이 아직 열려 있습니다.$\r$\n- 백신 프로그램이 파일을 검사하고 있습니다.$\r$\n- 설치 폴더의 쓰기 권한이 없습니다.$\r$\n$\r$\n해결 방법$\r$\n1. 작업 관리자에서 ${APP_EXECUTABLE_FILENAME}이 남아 있으면 끝냅니다.$\r$\n2. 설치 폴더를 연 탐색기 창을 닫습니다.$\r$\n3. 설치를 다시 실행합니다. 계속 안 되면 PC를 다시 시작한 뒤 설치하세요.$\r$\n$\r$\n설정과 차트 자료는 지워지지 않았습니다.$\r$\n자세한 기록: ${PENNY_LOG}"
LangString PennyErrUninstall 1033 "Setup error: the previous version could not be removed (error code $R0).$\r$\n$\r$\nInstall folder: $INSTDIR$\r$\n$\r$\nCommon causes$\r$\n- Penny Chart or a file in its folder is still open.$\r$\n- Antivirus software is scanning the files.$\r$\n- No write permission for the install folder.$\r$\n$\r$\nWhat to do$\r$\n1. End any ${APP_EXECUTABLE_FILENAME} left in Task Manager.$\r$\n2. Close File Explorer windows showing the install folder.$\r$\n3. Run setup again. If it still fails, restart the PC first.$\r$\n$\r$\nYour settings and chart data were not deleted.$\r$\nFull log: ${PENNY_LOG}"
LangString PennyErrFailed 1042 "설치 오류: 설치가 끝나기 전에 멈췄습니다.$\r$\n$\r$\n설치 폴더: $INSTDIR$\r$\n설치 창의 단계 목록에서 마지막 줄이 실패한 단계입니다.$\r$\n$\r$\n해결 방법$\r$\n1. Penny Chart를 모두 닫고 설치를 다시 실행합니다.$\r$\n2. 디스크 여유 공간(500MB 이상)과 설치 폴더의 쓰기 권한을 확인합니다.$\r$\n3. 백신이 설치 파일을 막았는지 확인합니다.$\r$\n$\r$\n자세한 기록: ${PENNY_LOG}"
LangString PennyErrFailed 1033 "Setup error: setup stopped before it finished.$\r$\n$\r$\nInstall folder: $INSTDIR$\r$\nThe last line in the setup step list is the step that failed.$\r$\n$\r$\nWhat to do$\r$\n1. Close Penny Chart and run setup again.$\r$\n2. Check free disk space (500 MB or more) and write permission for the folder.$\r$\n3. Check whether antivirus software blocked the setup file.$\r$\n$\r$\nFull log: ${PENNY_LOG}"
