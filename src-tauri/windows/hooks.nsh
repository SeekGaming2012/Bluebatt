; Remove the "Start with system" entry (written by tauri-plugin-autostart) so no broken
; startup item is left pointing at the deleted exe.
!macro NSIS_HOOK_POSTUNINSTALL
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Bluebatt"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Bluebatt"
!macroend
