# Bundled iPhone app

Tetherly.ipa and Tetherly.ipa.json go here (both gitignored). `pnpm tauri build` makes them (beforeBuildCommand runs `pnpm build:ios`, app/scripts/build-ios.mjs: xtool in WSL archlinux, unsigned IPA, stamped with the ios-app hash; skipped when the stamp already matches).
Build alone: `cd app && pnpm build:ios` (`--force` to rebuild). `TETHERLY_SKIP_IOS_BUILD=1` skips it; `TETHERLY_ALLOW_STALE_IPA=1` lets a release build through with a stale IPA.
See app/docs/setup-architecture.md, "The IPA build step".
