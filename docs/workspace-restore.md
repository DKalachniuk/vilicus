# Restoring work after a restart

Open the desktop app after a reboot. Each machine with recoverable sessions offers **Restore**
or **Discard saved sessions** and lists the project, task and type of each session. Closing the
window leaves the choice for next time. Sessions whose hosts survived a helper restart reconnect
automatically.

**Restore** opens workers under their previous task labels. Claude and Codex receive their saved
arguments and permission settings. When Vilicus has a conversation ID, it asks the provider to
resume that conversation. Otherwise it starts a fresh session. The original first prompt is sent
only on the original launch. Shells reopen in their last recorded filesystem directory, including
shells started with a custom command. Each opens at a fresh prompt.

If the helper cannot reopen a session, the app reports the launch error and offers the
remaining sessions again. Discarding drops those saved sessions. Project definitions stay on
the machine. Enabled project and root controllers follow their existing automatic startup
settings.
