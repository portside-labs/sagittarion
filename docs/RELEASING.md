# Releasing

Packages are built by the **Release** workflow (`.github/workflows/release.yml`)
whenever a `v*` tag is pushed, and attached to the GitHub release for the tag,
which it creates if it does not exist:

| Platform | Packages |
|---|---|
| macOS | `Sagittarion-<version>-arm64.dmg` / `.zip` (Apple silicon), `Sagittarion-<version>-x64.dmg` / `.zip` (Intel) |
| Windows | `Sagittarion-<version>-x64-setup.exe` (Inno Setup), `Sagittarion-<version>-x64-portable.zip` |
| Linux | `sagittarion_<version>_amd64.deb`, `sagittarion-<version>-linux-x64.tar.gz` (built on Ubuntu 22.04, glibc 2.35) |

plus `SHA256SUMS.txt`.

## Making a release

1. Set the version in the workspace `Cargo.toml` (`[workspace.package]`),
   run `cargo build` to update `Cargo.lock`, and merge that to `main` with CI
   green.
2. Write the release notes and create the release with its tag, which starts
   the workflow:

   ```bash
   gh release create v1.2.3 --target main --title "Sagittarion 1.2.3" --notes-file notes.md
   ```

   Or push a tag (`git tag -a v1.2.3 -m v1.2.3 && git push origin v1.2.3`);
   the workflow then creates the release with generated notes.

The workflow stops if the tag does not match the version in `Cargo.toml`. To
try the packaging without publishing anything, run the workflow by hand on a
branch (**Actions → Release → Run workflow**); the packages are kept as the
run's artifacts.

The scripts in `packaging/` work locally too, after
`cargo build --release --target <triple> -p sagittarion`:

```bash
packaging/macos/package.sh aarch64-apple-darwin 1.2.3 arm64 dist
packaging/linux/package.sh x86_64-unknown-linux-gnu 1.2.3 dist
iscc /DVersion=1.2.3 /DSourceDir=<folder with Sagittarion.exe> /DOutputDir=dist packaging\windows\sagittarion.iss
```

## macOS signing and notarization

Without a certificate the app is signed ad hoc, and Gatekeeper asks people to
allow it under System Settings → Privacy & Security the first time. An ad hoc
signature is a hash of the code, so to macOS every update is a different app:
the first launch after one asks for the login password to read the saved
passwords (once; they are all in one keychain item). With a Developer ID the
app keeps its identity (its team) across updates, and once allowed it is not
asked again. To sign with a Developer ID and notarize, add these repository
secrets:

| Secret | What it is |
|---|---|
| `MAC_CERT_P12_BASE64` | A **Developer ID Application** certificate with its private key, exported from Keychain Access as a `.p12`, then `base64 -i cert.p12 \| pbcopy`. |
| `MAC_CERT_PASSWORD` | The password chosen when exporting the `.p12`. |
| `APPLE_API_KEY_P8` | Contents of an App Store Connect API key (`AuthKey_XXXX.p8`) with the *Developer* role. |
| `APPLE_API_KEY_ID` | The key's ID (the `XXXX` in the file name). |
| `APPLE_API_ISSUER` | The issuer ID shown on the App Store Connect *Keys* page. |

With the certificate alone the app is signed with the hardened runtime but not
notarized; with the API key as well, the disk image is notarized and the
ticket stapled to it and to the app in the `.zip`.

Getting the certificate, once, in an Apple Developer Program account
(Portside Labs LLC):

1. Keychain Access → Certificate Assistant → *Request a Certificate From a
   Certificate Authority*, saved to disk.
2. developer.apple.com → Certificates → **+** → *Developer ID Application*,
   upload the request, download the `.cer` and double-click it.
3. In Keychain Access select the certificate together with its private key,
   *Export 2 items…* as `.p12` with a password. That file, base64 encoded, is
   `MAC_CERT_P12_BASE64`.

To sign locally, set `MACOS_SIGN_IDENTITY` to the certificate's name
(`Developer ID Application: Portside Labs LLC (TEAMID)`) before running
`packaging/macos/package.sh`, and `APPLE_API_KEY` (the `.p8` file's path),
`APPLE_API_KEY_ID` and `APPLE_API_ISSUER` to notarize.

Check a finished build with:

```bash
codesign --verify --deep --strict --verbose=2 /Applications/Sagittarion.app
spctl --assess --type execute --verbose=2 /Applications/Sagittarion.app
```

Windows and Linux builds are not signed.
