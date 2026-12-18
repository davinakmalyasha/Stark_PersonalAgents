; Stark Rune per-user bootstrap installer.
; First install/repair only: self-updates replace the whole install root
; through the shared rune-update supervisor, so this never prompts during
; an update. The uninstall entry at com.stark.rune (with InstallLocation)
; is what makes the root an owned install for in-app updates; the
; install.json receipt is written/backfilled by the app on first run.
Unicode true
!include "MUI2.nsh"

!ifndef STAGE
  !error "STAGE is required"
!endif
!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef OUTFILE
  !define OUTFILE "StarkRune-Setup.exe"
!endif
!ifndef ICON
  !define ICON "..\assets\stark.ico"
!endif

Name "Stark Rune ${VERSION}"
OutFile "${OUTFILE}"
Icon "${ICON}"
UninstallIcon "${ICON}"
VIProductVersion "2.7.0.0"
VIAddVersionKey "ProductName" "Stark Rune"
VIAddVersionKey "FileDescription" "Stark Rune Installer"
VIAddVersionKey "CompanyName" "Stark"
VIAddVersionKey "LegalCopyright" "Copyright (c) Stark"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
InstallDir "$LOCALAPPDATA\Programs\StarkRune"
InstallDirRegKey HKCU "Software\StarkRune" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma
SetCompressorDictSize 32
BrandingText "Stark Rune"

!define MUI_ABORTWARNING
!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_LANGUAGE "English"

Section "Stark Rune" SecMain
  SetOutPath "$INSTDIR"
  File /r "${STAGE}\*.*"
  CreateDirectory "$SMPROGRAMS\Stark Rune"
  CreateShortcut "$SMPROGRAMS\Stark Rune\Stark Rune.lnk" "$INSTDIR\StarkRune.exe" "" "$INSTDIR\stark.ico" 0
  CreateShortcut "$DESKTOP\Stark Rune.lnk" "$INSTDIR\StarkRune.exe" "" "$INSTDIR\stark.ico" 0
  ; Give both shortcuts the same taskbar identity as the running Rune window.
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\set-appid.ps1" "$DESKTOP\Stark Rune.lnk" "com.stark.rune"'
  Pop $0
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\set-appid.ps1" "$SMPROGRAMS\Stark Rune\Stark Rune.lnk" "com.stark.rune"'
  Pop $0
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\StarkRune" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "DisplayName" "Stark Rune"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "DisplayIcon" "$INSTDIR\stark.ico"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "Publisher" "Stark"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "UninstallString" "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "QuietUninstallString" "$INSTDIR\Uninstall.exe /S"
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune" "NoRepair" 1
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\StarkRune.exe"
  Delete "$INSTDIR\stark-rune.exe"
  Delete "$INSTDIR\stark-server.exe"
  Delete "$INSTDIR\install.json"
  Delete "$INSTDIR\VERSION.txt"
  Delete "$INSTDIR\README.txt"
  Delete "$INSTDIR\stark.ico"
  Delete "$INSTDIR\set-appid.ps1"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\models"
  RMDir /r "$INSTDIR\licenses"
  RMDir /r "$INSTDIR\runtime"
  RMDir /r "$INSTDIR\..\.StarkRune-updates"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Stark Rune\Stark Rune.lnk"
  RMDir "$SMPROGRAMS\Stark Rune"
  Delete "$DESKTOP\Stark Rune.lnk"
  DeleteRegKey HKCU "Software\StarkRune"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.stark.rune"
  ; Data under %LOCALAPPDATA%\StarkRune\data is intentionally preserved.
SectionEnd

Function .onInstSuccess
  Exec "$INSTDIR\StarkRune.exe"
FunctionEnd
