# App Depot Client release candidate

This candidate targets App Depot Server v0.11.0. The Desktop packages use the existing workspace version 0.5.0. Identify acceptance builds by their source commit and package checksums. The published Desktop v0.5.0 tag identifies an earlier build.

- Cloud Saves v2 uses application-level groups with target-specific locations. An authenticated refresh enrolls eligible installed saves under the effective account policy. Compatible releases can share a revision history across native and Proton layouts.
- Reset App Depot uses the shared Client Core on Desktop and Decky. The Windows Desktop control is available independently of storage-management support.
- On Windows software adapters, Desktop reuses unchanged frames and limits redraws for hover feedback to the changed region.

Physical cross-platform save acceptance is pending. See the [test matrix](../CONFORMANCE.md#physical-cloud-saves-v2-acceptance) and [Steam Deck catalog and runtime limitations](../STEAMOS_DECKY.md#first-play-in-gaming-mode). A future stable Desktop release requires an unused version and a matching annotated tag. Decky packages follow their separate distribution workflow.
