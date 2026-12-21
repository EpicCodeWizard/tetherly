!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    DetailPrint "Removing Tetherly's drivers, virtual devices and firewall rules..."
    ExecShellWait "runas" "$INSTDIR\tetherly.exe" "--tool-log $\"$TEMP\tetherly-uninstall.log$\" --tool uninstall-all" SW_HIDE
  ${EndIf}
!macroend
