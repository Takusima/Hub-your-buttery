; Hub-your-buttery per-user Windows installer.
Unicode true
RequestExecutionLevel user
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!include "LogicLib.nsh"

!define MUI_ICON "assets\\app.ico"
!define MUI_UNICON "assets\\app.ico"

!define APP_NAME "Hub-your-buttery"
!define APP_VERSION "0.5.0"
!define APP_EXE "hub-your-buttery.exe"
!define INSTALL_DIR "$LOCALAPPDATA\Programs\Hub-your-buttery"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Hub-your-buttery"

Name "Hub-your-buttery"
OutFile "dist\Hub-your-buttery-Setup.exe"
InstallDir "${INSTALL_DIR}"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
ShowInstDetails show
ShowUnInstDetails show

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "LICENSE"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Запустить Hub-your-buttery"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "Russian"

Section "Install"
  SetShellVarContext current
  ; Stop the previous copy before replacing its executable.
  nsExec::ExecToLog 'taskkill /F /IM ${APP_EXE}'
  Sleep 500
  SetOutPath "$INSTDIR"
  File "target\release\${APP_EXE}"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateDirectory "$SMPROGRAMS\Hub-your-buttery"
  CreateShortCut "$SMPROGRAMS\Hub-your-buttery\Hub-your-buttery.lnk" "$INSTDIR\${APP_EXE}"
  CreateShortCut "$SMPROGRAMS\Hub-your-buttery\Удалить Hub-your-buttery.lnk" "$INSTDIR\uninstall.exe"

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "Hub-your-buttery"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "Tako's"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\${APP_EXE}" "" "$INSTDIR\${APP_EXE}"
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  nsExec::ExecToLog 'taskkill /F /IM ${APP_EXE}'
  Sleep 300
  Delete "$SMPROGRAMS\Hub-your-buttery\Hub-your-buttery.lnk"
  Delete "$SMPROGRAMS\Hub-your-buttery\Удалить Hub-your-buttery.lnk"
  RMDir "$SMPROGRAMS\Hub-your-buttery"
  Delete "$DESKTOP\Hub-your-buttery.lnk"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Hub-your-buttery"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\${APP_EXE}"
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd