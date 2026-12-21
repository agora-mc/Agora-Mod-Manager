; Agora's command-line tool in the Windows (NSIS) installer, MASTER_SPEC section 28.4.
;
; The tool is opt-in: a checkbox on the Welcome page, unticked unless this
; install already has it. Ticked, agora.exe is copied beside the app and
; `agora installer-path add` puts the install folder on the user's PATH.
; Unticked after it was installed, the copy is deleted and the PATH entry
; taken out; a copy an older build left, with no answer recorded, is left
; alone. agora.exe edits PATH itself because NSIS cannot do it safely: its
; strings stop at 1024 characters, so a longer PATH read and written back here
; would be cut short.
;
; Updates, passive and silent installs skip the Welcome page and keep what the
; install already had; `/CLI` on the command line asks for the tool.
;
; Tauri includes this file near the top of its installer template (through
; tauri.bundle-cli-windows.conf.json), before the template and Modern UI
; define their own names. The functions below are compiled at that point, so
; they use only names defined here. The NSIS_HOOK_* macros are expanded later,
; inside the template's sections, where its names exist.

!include LogicLib.nsh
!include nsDialogs.nsh

; Staged by scripts/stage_cli_sidecar.py before the release build.
!define AGORA_CLI_SOURCE "${__FILEDIR__}\..\binaries\agora-x86_64-pc-windows-msvc.exe"
; The template's UNINSTKEY for the product name in tauri.conf.json. The answer
; is kept there for updates, and the uninstaller deletes the key. The install
; hook stops the build if the two ever differ.
!define AGORA_UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Agora Mod Manager"
!define AGORA_CLI_VALUE "CommandLineTool"
; Modern UI's default MUI_BGCOLOR for the Welcome page, which Tauri keeps.
; Modern UI defines it only at the first page, after this file.
!define AGORA_WELCOME_BACKGROUND "FFFFFF"

; "1" or "0" once the Welcome page has been left; empty when it was skipped.
Var AgoraCliChoice
Var AgoraCliCheckbox
Var AgoraCliNote

; The Welcome page is the first Modern UI page the template declares, so these
; are its callbacks.
!define MUI_PAGE_CUSTOMFUNCTION_SHOW AgoraCliWelcomeShow
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE AgoraCliWelcomeLeave

Function AgoraCliWelcomeShow
  ; The template and Modern UI share these registers; give them back unchanged.
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  ; Modern UI's welcome text is a label 130 dialog units tall, down to the
  ; bottom of the page. Shorten it to 88 so the checkbox is not under it. Its
  ; control ID is 1202: nsDialogs numbers controls from 1200, and Modern UI
  ; creates the side image, the title, then the text.
  FindWindow $0 "#32770" "" $HWNDPARENT
  GetDlgItem $1 $0 1202
  System::Call "*(i 0, i 0, i 195, i 88) p .r2"
  System::Call "user32::MapDialogRect(p r0, p r2)"
  System::Call "*$2(i, i, i .r3, i .r4)"
  System::Free $2
  ; SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE
  System::Call "user32::SetWindowPos(p r1, p 0, i 0, i 0, i r3, i r4, i 0x16)"

  ${NSD_CreateCheckbox} 120u 137u 195u 12u "Also install the command-line tool (optional)"
  Pop $AgoraCliCheckbox
  SetCtlColors $AgoraCliCheckbox "" "${AGORA_WELCOME_BACKGROUND}"
  ${NSD_CreateLabel} 132u 151u 183u 36u "Useful for local AI agents, scripts and other advanced uses. It is added to PATH, so you can run it as $\"agora$\" in a terminal."
  Pop $AgoraCliNote
  SetCtlColors $AgoraCliNote "" "${AGORA_WELCOME_BACKGROUND}"

  ; First visit: tick it only if this install already has the tool. Coming
  ; back with Back keeps the answer given.
  ${If} $AgoraCliChoice == ""
    ReadRegDWORD $AgoraCliChoice SHCTX "${AGORA_UNINSTKEY}" "${AGORA_CLI_VALUE}"
  ${EndIf}
  ${If} $AgoraCliChoice == 1
    ${NSD_Check} $AgoraCliCheckbox
  ${EndIf}
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

Function AgoraCliWelcomeLeave
  Push $0
  ${NSD_GetState} $AgoraCliCheckbox $0
  ${If} $0 == ${BST_CHECKED}
    StrCpy $AgoraCliChoice 1
  ${Else}
    StrCpy $AgoraCliChoice 0
  ${EndIf}
  Pop $0
FunctionEnd

!macro NSIS_HOOK_POSTINSTALL
  !if "${AGORA_UNINSTKEY}" != "${UNINSTKEY}"
    !error "cli-installer-hooks.nsh keeps its answer under ${AGORA_UNINSTKEY}, but this installer's key is ${UNINSTKEY}. Update AGORA_UNINSTKEY."
  !endif
  Push $R0

  ${If} $AgoraCliChoice == ""
    ; The Welcome page was skipped: keep what this install had, unless /CLI asks for the tool.
    ReadRegDWORD $AgoraCliChoice SHCTX "${UNINSTKEY}" "${AGORA_CLI_VALUE}"
    ClearErrors
    ${GetOptions} $CMDLINE "/CLI" $R0
    ${IfNot} ${Errors}
      StrCpy $AgoraCliChoice 1
    ${EndIf}
  ${EndIf}

  ${If} $AgoraCliChoice == 1
    DetailPrint "Installing the command-line tool"
    File "/oname=$INSTDIR\agora.exe" "${AGORA_CLI_SOURCE}"
    nsExec::ExecToLog '"$INSTDIR\agora.exe" installer-path add "$INSTDIR"'
    Pop $R0
    ${If} $R0 != 0
      DetailPrint "The command-line tool is not on PATH. Run it as $INSTDIR\agora.exe."
    ${EndIf}
    WriteRegDWORD SHCTX "${UNINSTKEY}" "${AGORA_CLI_VALUE}" 1
  ${Else}
    ; Unticked after this tool was installed: take it and its PATH entry out.
    ; A copy from a build before this choice existed has no answer recorded
    ; and is left alone.
    ReadRegDWORD $R0 SHCTX "${UNINSTKEY}" "${AGORA_CLI_VALUE}"
    ${If} $R0 == 1
    ${AndIf} ${FileExists} "$INSTDIR\agora.exe"
      nsExec::ExecToLog '"$INSTDIR\agora.exe" installer-path remove "$INSTDIR"'
      Pop $R0
      Delete "$INSTDIR\agora.exe"
    ${EndIf}
    WriteRegDWORD SHCTX "${UNINSTKEY}" "${AGORA_CLI_VALUE}" 0
  ${EndIf}
  Pop $R0
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; The template removes only the files it installed, so agora.exe is still
  ; here and its folder was not removed.
  ${If} ${FileExists} "$INSTDIR\agora.exe"
    ; An update installs again straight after, and puts the entry back or takes it out.
    ${If} $UpdateMode <> 1
      Push $R0
      nsExec::ExecToLog '"$INSTDIR\agora.exe" installer-path remove "$INSTDIR"'
      Pop $R0
      Pop $R0
    ${EndIf}
    Delete "$INSTDIR\agora.exe"
    RMDir "$INSTDIR"
  ${EndIf}
!macroend
