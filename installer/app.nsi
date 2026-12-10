; VibePing's installer: per user, no admin, the app and its command line (VibePing-cli.exe), with
; its licence and the third-party notices beside them.
; Built by installer\build.ps1:
;   makensis /DVERSION=0.1.0 /DVERSION4=0.1.0.0 /DEXE=<VibePing.exe> /DCLI=<VibePing-cli.exe>
;            /DLICENSE=<LICENSE> /DNOTICES=<THIRD-PARTY-NOTICES.txt> /DOUTFILE=<setup.exe> app.nsi
;
; Interactive: folder (inside the user's own profile only), install, finish (with "Run VibePing").
; /S /RUN    silent (an updater), then VibePing starts again.
; The new exes are unpacked next to the old ones first and swapped in only once they are
; complete. Either exe may be running (the command line as a background run, for up to a day), so
; each old copy steps aside (renamed, never overwritten). Both exes or neither: any failure puts
; back what was there, and only when every put-back step worked is the installed version said to
; be unchanged; otherwise the install says it is incomplete. An install killed between two
; renames, or an undo that could not finish, can leave a new exe beside an old one, or one of them
; missing: installing again puts that right. With /RUN whichever VibePing is then in place is
; started again. The uninstaller removes nothing until both exes (and old copies of them) are free.

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user
ManifestDPIAware true

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

; build.ps1 -Sign only (/DSIGN=<sign.json> /DSIGNED_UNINSTALLER=<copy>): sign.ps1 signs the
; uninstaller before it is packed (WriteUninstaller writes that signed file) and keeps a copy for
; build.ps1's check, then signs the finished installer. Any failure fails the build.
!ifdef SIGN
  !define SIGN_WITH '"$%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${__FILEDIR__}\sign.ps1" -Config "${SIGN}"'
  !uninstfinalize '${SIGN_WITH} -File "%1" -Keep "${SIGNED_UNINSTALLER}"' = 0
  !finalize '${SIGN_WITH} -File "%1"' = 0
!endif

!define NAME "VibePing"
!define CLI_NAME "VibePing-cli.exe"
!define PUBLISHER "Ted K. Johansen"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${NAME}"

Name "${NAME}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\${NAME}"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
BrandingText "${NAME} ${VERSION}"

VIProductVersion "${VERSION4}"
VIAddVersionKey "ProductName" "${NAME}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "${NAME} installer"
VIAddVersionKey "CompanyName" "${PUBLISHER}"
VIAddVersionKey "LegalCopyright" "${PUBLISHER}"

!define MUI_ICON "..\assets\app.ico"
!define MUI_UNICON "..\assets\app.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${NAME}.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Run ${NAME}"
!define MUI_DIRECTORYPAGE_TEXT_TOP "Setup will install ${NAME} in the folder below. It has to be a folder inside your own user folder ($PROFILE), so no other account on this PC can change the app. For a folder anywhere else, Next stays greyed out."

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Started by an updater (/RUN): start VibePing, whichever version is in place.
Function RestartIfAsked
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/RUN" $R1
  ${IfNot} ${Errors}
  ${AndIf} ${FileExists} "$INSTDIR\${NAME}.exe"
    Exec '"$INSTDIR\${NAME}.exe"'
  ${EndIf}
FunctionEnd

; Only a folder inside the user's own profile, $PROFILE or $LOCALAPPDATA: a
; folder made anywhere else, say C:\Tools\${NAME}, inherits the drive's "Authenticated Users:
; Modify", so another account on the PC could swap the exe. No ".." anywhere, so a path that
; starts in the profile can't climb out of it. $R8 is 1 when $INSTDIR is fine, else 0.
Function CheckInstDir
  StrCpy $R8 0
  StrLen $R6 $INSTDIR
  StrCpy $R5 0
  ${DoWhile} $R5 < $R6
    StrCpy $R4 $INSTDIR 2 $R5
    ${If} $R4 == ".."
      Return
    ${EndIf}
    IntOp $R5 $R5 + 1
  ${Loop}
  ${If} $PROFILE != ""
    StrLen $R5 "$PROFILE\"
    StrCpy $R4 $INSTDIR $R5
    ${If} $R4 == "$PROFILE\"
    ${AndIf} $R6 > $R5
      StrCpy $R8 1
    ${EndIf}
  ${EndIf}
  ${If} $LOCALAPPDATA != ""
    StrLen $R5 "$LOCALAPPDATA\"
    StrCpy $R4 $INSTDIR $R5
    ${If} $R4 == "$LOCALAPPDATA\"
    ${AndIf} $R6 > $R5
      StrCpy $R8 1
    ${EndIf}
  ${EndIf}
FunctionEnd

; The folder page: Next stays greyed out for a folder CheckInstDir refuses.
Function .onVerifyInstDir
  Call CheckInstDir
  ${If} $R8 != 1
    Abort
  ${EndIf}
FunctionEnd

; Ends the install with this message and exit code. The .new copies go; nothing else is touched
; here (Undo puts back what the install had moved first).
!macro Fail code message
  Delete "$INSTDIR\${NAME}.exe.new"
  Delete "$INSTDIR\${CLI_NAME}.new"
  DetailPrint "${message}"
  Call RestartIfAsked
  SetErrorLevel ${code}
  Abort "${message}"
!macroend

; Rename $0 to $1, a few tries (an antivirus scan can hold a new file for a moment). Errors set
; when it never worked.
Function RenameRetry
  StrCpy $R3 0
  ${Do}
    ClearErrors
    Rename $0 $1
    ${IfNot} ${Errors}
      Return
    ${EndIf}
    IntOp $R3 $R3 + 1
    Sleep 300
  ${LoopWhile} $R3 < 10
  SetErrors
FunctionEnd

; What this install has moved, so Undo can put it back.
Var ExeTo
Var CliTo
Var ExeAside
Var CliAside
Var ExePlaced
Var CliPlaced
Var Broken

; Where the old copy of "$INSTDIR\$R2" will step aside: $R2.old, or $R2.old2 while the last
; update's old copy still runs (a running copy can't be deleted). $R9: that name, "" when there is
; no old copy. $R0: 1 when both names are still taken by running copies, else 0.
Function AsideName
  StrCpy $R0 0
  StrCpy $R9 ""
  Delete "$INSTDIR\$R2.old"
  Delete "$INSTDIR\$R2.old2"
  ${If} ${FileExists} "$INSTDIR\$R2"
    StrCpy $R9 "$INSTDIR\$R2.old"
    ${If} ${FileExists} $R9
      StrCpy $R9 "$INSTDIR\$R2.old2"
      ${If} ${FileExists} $R9
        StrCpy $R0 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

; Puts back what this install moved, in reverse: each new exe already in its name moves back to
; its .new name (Fail then deletes the .new files), each old one back in its name (on a first
; install there is none, so the folder is left without the exes), each step as patiently as the
; swap's own (RenameRetry: an antivirus scan holding the fresh file for a moment must not leave a
; new VibePing.exe beside an old VibePing-cli.exe). Each step is checked: $Broken is 1 afterwards
; when one did not work.
Function PutBack
  StrCpy $Broken 0
  ${If} $ExePlaced == 1
    StrCpy $0 "$INSTDIR\${NAME}.exe"
    StrCpy $1 "$INSTDIR\${NAME}.exe.new"
    Call RenameRetry
    IfErrors 0 +2
      StrCpy $Broken 1
  ${EndIf}
  ${If} $CliPlaced == 1
    StrCpy $0 "$INSTDIR\${CLI_NAME}"
    StrCpy $1 "$INSTDIR\${CLI_NAME}.new"
    Call RenameRetry
    IfErrors 0 +2
      StrCpy $Broken 1
  ${EndIf}
  ${If} $ExeAside != ""
    StrCpy $0 $ExeAside
    StrCpy $1 "$INSTDIR\${NAME}.exe"
    Call RenameRetry
    IfErrors 0 +2
      StrCpy $Broken 1
  ${EndIf}
  ${If} $CliAside != ""
    StrCpy $0 $CliAside
    StrCpy $1 "$INSTDIR\${CLI_NAME}"
    Call RenameRetry
    IfErrors 0 +2
      StrCpy $Broken 1
  ${EndIf}
FunctionEnd

; A step failed after something had moved: put it back, then say what is true. Only when every
; put-back step worked is the installed version unchanged.
!macro Undo code message
  Call PutBack
  ${If} $Broken == 1
    !insertmacro Fail ${code} "${message}, and the old version could not be put back fully: the install is incomplete. Install again."
  ${Else}
    !insertmacro Fail ${code} "${message}; the installed version is unchanged."
  ${EndIf}
!macroend

Section "Install"
  ; Again here, before anything is made: a silent install (/S, /D=, an old install's folder from
  ; the registry) never shows the folder page.
  Call CheckInstDir
  ${If} $R8 != 1
    !insertmacro Fail 5 "${NAME} installs only inside your own user folder ($PROFILE), so no other account on this PC can change it; the installed version is unchanged."
  ${EndIf}
  SetOutPath "$INSTDIR"
  SetOverwrite on
  StrCpy $ExeAside ""
  StrCpy $CliAside ""
  StrCpy $ExePlaced 0
  StrCpy $CliPlaced 0

  ; Both exes or neither, on a first install as on an update. 1. Both unpacked in full beside the
  ; old ones, under .new: nothing in use is touched yet.
  Delete "$INSTDIR\${NAME}.exe.new"
  Delete "$INSTDIR\${CLI_NAME}.new"
  ClearErrors
  File "/oname=${NAME}.exe.new" "${EXE}"
  ${If} ${Errors}
    !insertmacro Fail 2 "Could not unpack ${NAME}.exe; the installed version is unchanged."
  ${EndIf}
  ClearErrors
  File "/oname=${CLI_NAME}.new" "${CLI}"
  ${If} ${Errors}
    !insertmacro Fail 2 "Could not unpack ${CLI_NAME}; the installed version is unchanged."
  ${EndIf}
  ; 2. What can be checked before anything moves: where each old copy will step aside.
  StrCpy $R2 "${CLI_NAME}"
  Call AsideName
  ${If} $R0 == 1
    !insertmacro Fail 3 "Older copies of ${CLI_NAME} are still running (commands that go on in the background); stop them or let them end, then install again. The installed version is unchanged."
  ${EndIf}
  StrCpy $CliTo $R9
  StrCpy $R2 "${NAME}.exe"
  Call AsideName
  ${If} $R0 == 1
    !insertmacro Fail 3 "Older copies of ${NAME} are still running; close them and install again. The installed version is unchanged."
  ${EndIf}
  StrCpy $ExeTo $R9
  ; 3. The old copies step aside (a running exe can be renamed, not overwritten).
  ${If} $CliTo != ""
    StrCpy $0 "$INSTDIR\${CLI_NAME}"
    StrCpy $1 $CliTo
    Call RenameRetry
    ${If} ${Errors}
      !insertmacro Fail 3 "${CLI_NAME} could not be replaced; the installed version is unchanged."
    ${EndIf}
    StrCpy $CliAside $CliTo
  ${EndIf}
  ${If} $ExeTo != ""
    StrCpy $0 "$INSTDIR\${NAME}.exe"
    StrCpy $1 $ExeTo
    Call RenameRetry
    ${If} ${Errors}
      !insertmacro Undo 3 "${NAME}.exe could not be replaced"
    ${EndIf}
    StrCpy $ExeAside $ExeTo
  ${EndIf}
  ; 4. The new ones take the names.
  StrCpy $0 "$INSTDIR\${CLI_NAME}.new"
  StrCpy $1 "$INSTDIR\${CLI_NAME}"
  Call RenameRetry
  ${If} ${Errors}
    !insertmacro Undo 4 "Could not put the new ${CLI_NAME} in place"
  ${EndIf}
  StrCpy $CliPlaced 1
  StrCpy $0 "$INSTDIR\${NAME}.exe.new"
  StrCpy $1 "$INSTDIR\${NAME}.exe"
  Call RenameRetry
  ${If} ${Errors}
    !insertmacro Undo 4 "Could not put the new ${NAME}.exe in place"
  ${EndIf}
  StrCpy $ExePlaced 1
  ; 5. Both new ones are in place. The old copies go now, or with the next install while they
  ; still run (a window, a command in the background).
  ${If} $ExeAside != ""
    Delete $ExeAside
  ${EndIf}
  ${If} $CliAside != ""
    Delete $CliAside
  ${EndIf}

  ; VibePing's licence (AGPL-3.0) and the third-party notices, next to the exe.
  File "/oname=LICENSE.txt" "${LICENSE}"
  File "/oname=THIRD-PARTY-NOTICES.txt" "${NOTICES}"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\${NAME}.lnk" "$INSTDIR\${NAME}.exe"

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${NAME}.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" $0

  Call RestartIfAsked
SectionEnd

; Settings (%APPDATA%\com.tedkj.vibeping) and local state (%LOCALAPPDATA%\com.tedkj.vibeping)
; stay: a reinstall finds them where they were. An install on a removable disk, or one with a file
; named `portable` beside it, runs portable (portable.rs), so its data is in ${NAME}-data beside
; the exe: it stays too, and the uninstaller says where.

; The uninstaller's handles on the two exes and their old copies (0: not there), whether each is
; marked for deletion (1), refused the mark (2) or neither (0), and what stopped it: $AppBusy and
; $CmdBusy (1: running), $ErrNo (another Windows error).
Var H1
Var H2
Var H3
Var H4
Var H5
Var H6
Var D1
Var D2
Var D3
Var D4
Var D5
Var D6
Var AppBusy
Var CmdBusy
Var ErrNo
Var Kept

; Takes hold of ${file}: opened for delete access with no sharing, so from now on nothing can open
; or start it. The name itself is opened, never what a link there points at
; (FILE_FLAG_OPEN_REPARSE_POINT, 0x00200000), so the delete mark can only land on a file in
; $INSTDIR. That open succeeds even while the exe runs (measured); it fails with a sharing
; violation (32) when something holds the file open, which is "running" for ${busy}; any other
; failure is kept as what it is ($ErrNo). Not there: ${handle} stays 0.
!macro Hold handle file busy
  StrCpy ${handle} 0
  ${If} ${FileExists} "${file}"
    System::Call 'kernel32::CreateFileW(w "${file}", i 0x10000, i 0, p 0, i 3, i 0x00200000, p 0) p .r0 ?e'
    Pop $1
    ${If} $0 = -1
      ${If} $1 = 32
        StrCpy ${busy} 1
      ${Else}
        StrCpy $ErrNo $1
      ${EndIf}
    ${Else}
      StrCpy ${handle} $0
    ${EndIf}
  ${EndIf}
!macroend

; Marks a held file for deletion (it goes when its handle closes). Windows refuses that (5) for an
; exe that is running, and for a read-only file: ${done} = 2, told apart after the handles close.
!macro Mark handle done
  StrCpy ${done} 0
  ${If} ${handle} != 0
    System::Call 'kernel32::SetFileInformationByHandle(p ${handle}, i 4, *i 1, i 1) i .r0 ?e'
    Pop $1
    ${If} $0 = 0
      StrCpy ${done} 2
      StrCpy $ErrNo $1
    ${Else}
      StrCpy ${done} 1
    ${EndIf}
  ${EndIf}
!macroend

; Takes a mark back (nothing is deleted when its handle closes).
!macro Unmark handle done
  ${If} ${done} = 1
    System::Call 'kernel32::SetFileInformationByHandle(p ${handle}, i 4, *i 0, i 1) i .r0'
    ; Taken back or not: when not, the file goes when its handle closes, and the message after
    ; must not say nothing was removed ($Kept 0).
    ${If} $0 = 0
      StrCpy $Kept 0
    ${EndIf}
  ${EndIf}
!macroend

!macro Let handle
  ${If} ${handle} != 0
    System::Call 'kernel32::CloseHandle(p ${handle})'
  ${EndIf}
!macroend

; A refused mark, told apart once every handle is closed: a running exe can't be opened for
; writing (32, measured), so that is ${busy}; anything else (a read-only file: 5) keeps its number.
!macro Why done file busy
  ${If} ${done} = 2
    System::Call 'kernel32::CreateFileW(w "${file}", i 0x40010000, i 0, p 0, i 3, i 0, p 0) p .r0 ?e'
    Pop $1
    ${If} $0 = -1
    ${AndIf} $1 = 32
      StrCpy ${busy} 1
    ${Else}
      ${If} $0 != -1
        System::Call 'kernel32::CloseHandle(p r0)'
      ${EndIf}
      ${If} $0 = -1
        StrCpy $ErrNo $1
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

; One file deleted; when it stays, its name is added to $R7 (what is left).
!macro Remove file
  Delete "${file}"
  ${If} ${FileExists} "${file}"
    StrCpy $R7 "$R7 ${file}"
  ${EndIf}
!macroend

; Adds ${file} to $R7 when it is still there.
!macro Left file
  ${If} ${FileExists} "${file}"
    StrCpy $R7 "$R7 ${file}"
  ${EndIf}
!macroend

Section "Uninstall"
  ; The check is the act: each exe and old copy is held (nothing can start it from then on) and
  ; marked for deletion; only when all six are held and marked are the handles closed, which
  ; deletes them all. If any one cannot be, every mark is taken back and every handle closed:
  ; nothing is removed, and the message names what stopped it.
  StrCpy $AppBusy 0
  StrCpy $CmdBusy 0
  StrCpy $ErrNo 0
  StrCpy $Kept 1
  !insertmacro Hold $H1 "$INSTDIR\${NAME}.exe" $AppBusy
  !insertmacro Hold $H2 "$INSTDIR\${NAME}.exe.old" $AppBusy
  !insertmacro Hold $H3 "$INSTDIR\${NAME}.exe.old2" $AppBusy
  !insertmacro Hold $H4 "$INSTDIR\${CLI_NAME}" $CmdBusy
  !insertmacro Hold $H5 "$INSTDIR\${CLI_NAME}.old" $CmdBusy
  !insertmacro Hold $H6 "$INSTDIR\${CLI_NAME}.old2" $CmdBusy
  !insertmacro Mark $H1 $D1
  !insertmacro Mark $H2 $D2
  !insertmacro Mark $H3 $D3
  !insertmacro Mark $H4 $D4
  !insertmacro Mark $H5 $D5
  !insertmacro Mark $H6 $D6
  StrCpy $R6 0
  ${If} $AppBusy != 0
  ${OrIf} $CmdBusy != 0
  ${OrIf} $ErrNo != 0
    StrCpy $R6 1
    !insertmacro Unmark $H1 $D1
    !insertmacro Unmark $H2 $D2
    !insertmacro Unmark $H3 $D3
    !insertmacro Unmark $H4 $D4
    !insertmacro Unmark $H5 $D5
    !insertmacro Unmark $H6 $D6
  ${EndIf}
  !insertmacro Let $H1
  !insertmacro Let $H2
  !insertmacro Let $H3
  !insertmacro Let $H4
  !insertmacro Let $H5
  !insertmacro Let $H6
  ${If} $R6 = 1
    ; Each refused mark told apart: running (or open elsewhere), or another Windows error (the
    ; mark's own number stays when the write probe tells nothing more).
    !insertmacro Why $D1 "$INSTDIR\${NAME}.exe" $AppBusy
    !insertmacro Why $D2 "$INSTDIR\${NAME}.exe.old" $AppBusy
    !insertmacro Why $D3 "$INSTDIR\${NAME}.exe.old2" $AppBusy
    !insertmacro Why $D4 "$INSTDIR\${CLI_NAME}" $CmdBusy
    !insertmacro Why $D5 "$INSTDIR\${CLI_NAME}.old" $CmdBusy
    !insertmacro Why $D6 "$INSTDIR\${CLI_NAME}.old2" $CmdBusy
    ; A sharing error can't tell a running exe from one merely open in another program (Explorer
    ; reading its icon, a virus scan): the words say both. Whether anything went: $Kept.
    ${If} $Kept = 1
      StrCpy $R8 "Nothing was removed."
    ${Else}
      StrCpy $R8 "Some of its files could not be kept and are gone, so the install may be incomplete: install ${NAME} again, or uninstall again once nothing uses it."
    ${EndIf}
    ${If} $AppBusy = 1
    ${AndIf} $CmdBusy = 1
      MessageBox MB_OK|MB_ICONEXCLAMATION "${NAME} is running or open in another program, and so is a ${NAME} command (${CLI_NAME}). Close them or let them end, then uninstall again. $R8" /SD IDOK
    ${ElseIf} $AppBusy = 1
      MessageBox MB_OK|MB_ICONEXCLAMATION "${NAME} is running or open in another program. Close it, then uninstall again. $R8" /SD IDOK
    ${ElseIf} $CmdBusy = 1
      MessageBox MB_OK|MB_ICONEXCLAMATION "A ${NAME} command (${CLI_NAME}) is still running or open in another program. Stop it or let it end, then uninstall again. $R8" /SD IDOK
    ${Else}
      MessageBox MB_OK|MB_ICONEXCLAMATION "${NAME}'s files could not be removed: Windows refused to let them go (error $ErrNo). $R8" /SD IDOK
    ${EndIf}
    SetErrorLevel 3
    Abort
  ${EndIf}
  ; The handles are closed: the six are gone, then the rest goes. ($R7: what is still there.)
  StrCpy $R7 ""
  !insertmacro Left "$INSTDIR\${NAME}.exe"
  !insertmacro Left "$INSTDIR\${NAME}.exe.old"
  !insertmacro Left "$INSTDIR\${NAME}.exe.old2"
  !insertmacro Left "$INSTDIR\${CLI_NAME}"
  !insertmacro Left "$INSTDIR\${CLI_NAME}.old"
  !insertmacro Left "$INSTDIR\${CLI_NAME}.old2"
  !insertmacro Remove "$INSTDIR\${NAME}.exe.new"
  !insertmacro Remove "$INSTDIR\${CLI_NAME}.new"
  !insertmacro Remove "$INSTDIR\LICENSE.txt"
  !insertmacro Remove "$INSTDIR\THIRD-PARTY-NOTICES.txt"
  ${If} $R7 != ""
    ; Something stayed: the uninstall is incomplete. The uninstaller, its Start menu shortcut
    ; and its entry in Settings stay too, so it can be run again.
    MessageBox MB_OK|MB_ICONEXCLAMATION "The uninstall of ${NAME} is incomplete; these files are still there:$R7. Close what uses them and uninstall again." /SD IDOK
    SetErrorLevel 4
    Abort
  ${EndIf}
  Delete "$INSTDIR\uninstall.exe"
  Delete "$SMPROGRAMS\${NAME}.lnk"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  ${If} ${FileExists} "$INSTDIR\${NAME}-data\*.*"
    DetailPrint "Your settings and saved lists were kept in $INSTDIR\${NAME}-data."
    MessageBox MB_OK|MB_ICONINFORMATION "${NAME} is uninstalled. Your settings and saved lists were kept in $INSTDIR\${NAME}-data. Delete that folder if you don't need them any more." /SD IDOK
  ${EndIf}
SectionEnd
