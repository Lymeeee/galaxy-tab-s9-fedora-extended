# Repository Conventions

## Packaging & Updates

- All Fedora 45 userspace RPM workflows (`userspace`, `dynpart`, `fingerprint-runtime`, `fingerprint`, `camera`, `mutter-edr`, `vaapi`, `librepods`) publish to the self-hosted GitHub Pages DNF repository (`gh-pages` branch, `f45/aarch64/`) via `.github/workflows/publish-rpm.yml`.
- `/etc/yum.repos.d/gts9wifi.repo` uses `priority=10` (beating Fedora official repos at `99`), so userspace updates are simply `sudo dnf upgrade` (add `--refresh` right after CI finishes).
- `gts9wifi-update` only handles non-DNF device operations: `check`, `kernel --flash`, `rollback`, `calib`, and `wifi`.
- **Mandatory rule when changing any RPM component:** always bump `Version` or `Release` in the corresponding `.spec` file (and add a `%changelog` entry) before pushing to `main`. If the EVR does not increase, `dnf upgrade` will report nothing to update.
