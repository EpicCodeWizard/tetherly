# Bundled iPhone app

Tetherly.ipa and Tetherly.ipa.json go here (both gitignored). `pnpm build:ios` (scripts/build-ios.mjs) puts them here: built with xtool in WSL from a tetherly-ios checkout next to this repo (or `TETHERLY_IOS_DIR`), or downloaded from the release pinned in ios-pin.json.
Run `pnpm build:ios` (`--force` to rebuild). `TETHERLY_SKIP_IOS_BUILD=1` skips it; `TETHERLY_ALLOW_STALE_IPA=1` lets a release build through with a stale IPA.
