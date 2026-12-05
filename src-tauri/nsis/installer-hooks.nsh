; Tauri NSIS installer hooks. Included near the top of Tauri's installer.nsi
; template, so macro bodies may only use the template's defines/variables
; (PRODUCTNAME, MANUFACTURER, $INSTDIR, $UpdateMode, ...) at insertion time,
; which is how they are used below. Template symbols that only some bundler
; versions define (e.g. WINDOWSUNINSTKEY, added in tauri-bundler 2.13) are
; deliberately not used: NSIS only compiles at release time, where nothing
; would catch a missing one.

; Every release before the product rename shipped as "Mullion Helper". Its
; per-product registry keys and shortcuts are named after that; the install
; directory, main binary (mullion-helper.exe, from the Cargo package name),
; bundle identifier and app data dir are not, and must stay put.
!define MULLION_LEGACY_PRODUCTNAME "Mullion Helper"

Var MullionDefaultDir
Var MullionLegacyDir

!macro NSIS_HOOK_PREINSTALL
  !insertmacro CheckIfAppIsRunning "mullion-bridge-worker.exe" "Mullion Bridge Worker"

  ; Keep the install directory "Mullion Helper". The template's default for
  ; productName "Mullion" is $LOCALAPPDATA\Mullion, which is the Mullion
  ; server's default Windows install root and the retired legacy helper's
  ; directory (see migration.rs); the tray must never install into it. An
  ; upgrade from a "Mullion Helper" install also lands in place this way, so
  ; the main binary path, and with it the mullion:// command, autostart entry
  ; and pins, is unchanged. Only the template default is redirected: a
  ; directory the user picked, or one restored from a previous "Mullion"
  ; install, is kept. (A user who explicitly picks $LOCALAPPDATA\Mullion on
  ; the directory page is redirected too: it is indistinguishable from the
  ; default, and the server's directory is the wrong place either way.)
  ${If} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}"
    StrCpy $MullionDefaultDir $INSTDIR
    ReadRegStr $MullionLegacyDir HKCU "Software\${MANUFACTURER}\${MULLION_LEGACY_PRODUCTNAME}" ""
    ${If} $MullionLegacyDir == ""
      StrCpy $MullionLegacyDir "$LOCALAPPDATA\${MULLION_LEGACY_PRODUCTNAME}"
    ${EndIf}
    StrCpy $INSTDIR $MullionLegacyDir
    SetOutPath $INSTDIR
    ; The template's SetOutPath created the default directory if it was
    ; missing. Plain RMDir only removes it while empty; never /r, it may be
    ; the server's install root.
    RMDir $MullionDefaultDir
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Retire what the "Mullion Helper" product name left behind. The template
  ; has just written the same data under the new name.
  ReadRegStr $MullionLegacyDir HKCU "Software\${MANUFACTURER}\${MULLION_LEGACY_PRODUCTNAME}" ""
  ${If} $MullionLegacyDir != ""
  ${AndIf} $MullionLegacyDir != $INSTDIR
  ${AndIf} ${FileExists} "$MullionLegacyDir\uninstall.exe"
    ; Only when the user chose a different directory for this install: the
    ; old copy is a separate install, so uninstall it rather than leave a
    ; second tray behind. /UPDATE keeps its Run value for the app's own
    ; launch-at-login migration (autostart_rename.rs); _?= makes ExecWait
    ; wait for the uninstaller instead of a copy of it. It leaves the
    ; mullion:// key alone, which now points at this install.
    ExecWait '"$MullionLegacyDir\uninstall.exe" /S /UPDATE _?=$MullionLegacyDir'
    Delete "$MullionLegacyDir\uninstall.exe"
    RMDir "$MullionLegacyDir"
    Delete "$SMPROGRAMS\${MULLION_LEGACY_PRODUCTNAME}.lnk"
    Delete "$DESKTOP\${MULLION_LEGACY_PRODUCTNAME}.lnk"
  ${EndIf}

  ; Same directory (the normal upgrade): the old Add/Remove Programs entry
  ; and install-location key now describe this install under a stale name.
  ; HKCU because tauri.conf.json sets installMode "currentUser"; a
  ; perMachine/both install would write these under HKLM/SHCTX instead.
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${MULLION_LEGACY_PRODUCTNAME}"
  DeleteRegKey HKCU "Software\${MANUFACTURER}\${MULLION_LEGACY_PRODUCTNAME}"

  ; Shortcuts are named after the product. An update (/UPDATE) never creates
  ; new ones, so rename the old ones (same target, same AppUserModelID);
  ; where a new one already exists, drop the old duplicate.
  !insertmacro MULLION_RENAME_LEGACY_SHORTCUT "$SMPROGRAMS"
  !insertmacro MULLION_RENAME_LEGACY_SHORTCUT "$DESKTOP"
!macroend

!macro MULLION_RENAME_LEGACY_SHORTCUT DIR
  ${If} ${FileExists} "${DIR}\${MULLION_LEGACY_PRODUCTNAME}.lnk"
    ${If} ${FileExists} "${DIR}\${PRODUCTNAME}.lnk"
      Delete "${DIR}\${MULLION_LEGACY_PRODUCTNAME}.lnk"
    ${Else}
      Rename "${DIR}\${MULLION_LEGACY_PRODUCTNAME}.lnk" "${DIR}\${PRODUCTNAME}.lnk"
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; A full uninstall before the app ever ran under the new name would
  ; otherwise leave the old launch-at-login value behind (the template only
  ; removes the one named after the current product).
  ${If} $UpdateMode <> 1
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${MULLION_LEGACY_PRODUCTNAME}"
  ${EndIf}
!macroend
