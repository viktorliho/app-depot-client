# App Depot Decky v0.4.0-beta.1

Open **Account** in Gaming Mode to see the connected Server and account, use Quick Connect or password sign-in, switch accounts, sign out, or continue as Guest when permitted. PAT access remains available. Server v0.8.0 verifies the identity behind each device session. Favorites and Hidden synchronize across devices. Hidden and Restore update verified public Steam shortcuts while preserving their AppIDs and Steam Input settings.

Private applications appear only inside the authenticated Decky interface and use the existing First Play wrapper. Old managed private shortcuts are anonymized after Steam ownership verification. Unresolved cleanup remains pending and public synchronization continues. App Depot and Steam accounts are independent. Visibility changes affect the shared Steam library. App Depot account isolation covers its own interfaces. Anyone sharing the OS account can access local files.

Before upgrading, close the client and back up both library roots and metadata if rollback is needed. Schema 9 is incompatible with older Clients. Migration quarantines unfinished historical jobs with ambiguous ownership and preserves installed applications and prefixes. Device sessions use Secret Service when available. The SteamOS fallback stores the device bearer unencrypted in an owner-only file. PATs require native credential storage. Use HTTPS where possible. LAN HTTP exposes credentials and pairing traffic in transit.

The owner passed all 10 Steam Deck checks, including Quick Connect, password sign-in, session persistence, account switching, Hidden/Restore, public shortcuts and private First Play. Steam Machine physical acceptance is deferred. Install or upgrade using the version-pinned AppDepot-Decky-Installer.desktop in Desktop Mode.
