# Sparse package: Windows 11 top-level context menu

Windows 11 shows third-party commands in its top-level context menu only for apps with package
identity. Lighter is a plain Win32 install, so it registers a *sparse package*
(`Lighter.ShellExtension`): an MSIX that holds just a manifest, whose external location is
the install directory. The manifest declares `desktop4:FileExplorerContextMenus` for `*` and
`Directory` and a `com:SurrogateServer` for `lighter_shell_ext.dll`, the same `IExplorerCommand`
the Windows 10 registry verbs use.

The files here are generated references, kept so reviewers can read what ships. A unit test in
`crates/lighter-shell-win` fails when they drift; refresh them with
`LIGHTER_BLESS=1 cargo test -p lighter-shell-win --lib packaging_reference_files_are_current`.

| File | Use |
| --- | --- |
| `AppxManifest.xml` | The sparse package manifest (publisher and version are filled in per build). |
| `lighter.exe.manifest` | Application manifest for `lighter.exe`: package identity (`msix` element), long paths, UTF-8 code page. |

## Building the package

Releases ship `Lighter.ShellExtension.msix` **unsigned**, publisher `CN=The Lighter Authors`
(docs/DISTRIBUTION.md §3, §4.1.3). Every PC signs its own copy during `lighter shell install`
(below), so there is no release signing key.

```text
lighter-sparse-manifest --out <layout> --publisher "CN=The Lighter Authors" --exe-manifest <dist>\lighter.exe.manifest
makeappx pack /d <layout> /p <dist>\Lighter.ShellExtension.msix /nv /o
```

- MakeAppx comes from the newest installed Windows SDK, or from `LIGHTER_WINSDK_BIN`.
- For experiments with a pre-signed package, `--dev-cert <dir> --pack <file.msix>` signs with a
  self-signed development certificate. Windows installs packages signed with it only after the
  `.cer` is in `Cert:\LocalMachine\TrustedPeople` (`lighter_shell_ext::trust_certificate`, from an
  elevated prompt); package deployment ignores the user's own `TrustedPeople`. A signed package
  next to the DLL is registered as it is. With Developer Mode on, the unsigned layout at
  `<install dir>\sparse\` can be registered directly instead.

## Install layout

```text
<install dir>\
  lighter.exe                       embeds lighter.exe.manifest (RT_MANIFEST, id 1)
  lighter_shell_ext.dll
  Lighter.ShellExtension.msix       unsigned
  Assets\                           the layout's Assets folder; Windows resolves logos here
```

The identity in `lighter.exe.manifest` must match the package (`publisher`, `packageName`
`Lighter.ShellExtension`, `applicationId` `Lighter`), so it is generated from the same
publisher as the package.

## `lighter shell install`

On Windows 11 it signs a copy of the package on this PC (`crates/lighter-shell-win/src/win/local_sign.rs`):

1. copy the package into a fresh work folder (per user `%LOCALAPPDATA%\Lighter\shell\<random>`,
   all users `<install dir>\shell\<random>`) and check the copy's SHA-256;
2. create an RSA-3072 key under a random name in the user's (all users: the machine's) key
   store, never exportable, and a self-signed certificate for it: subject = the package
   publisher, code signing only, `cA=false`, valid until 2049-12-31, friendly name
   `Lighter shell extension (this PC only)`;
3. sign the copy with `SignerSignEx2` (loaded from System32), SHA-256, no timestamp;
4. delete the key and check that it is gone and that no `My` store holds the certificate. An
   ephemeral (unnamed) key would be better, but `SignerSignEx2` rejects one with
   `CRYPT_E_NOT_FOUND`; keys a crashed install left behind are deleted by the next one;
5. trust the public certificate in `TrustedPeople` (never `Root`), record its thumbprint in
   `Software\Lighter\Shell` (HKCU or HKLM), register the package, delete the work folder.

Then it removes the classic registry verbs, because Windows 11 also lists packaged commands under
"Show more options". On Windows 10, or when any step fails, it registers the classic verbs
instead (exit code 0) and records why; `lighter shell status` and the first line of the install
output (which the shell log keeps) show the reason.

- **Per user** (no administrator rights): the certificate goes to `CurrentUser\TrustedPeople`.
  On Windows 11 build 26300 package deployment does not accept it (`0x800B0109`, it reads only
  the machine's stores), so per-user installations end up with the classic verbs under "Show
  more options", and the certificate is taken back at once.
- **All users** (`--all-users`, elevated or SYSTEM): refuses an install directory that anyone but
  SYSTEM, Administrators or TrustedInstaller can change (or replace through a parent folder).
  The certificate goes to `LocalMachine\TrustedPeople`, the package is staged and provisioned for
  every account and registered for the administrator running it; the signed copy stays in
  `<install dir>\shell\` until uninstall. The `lighter:` links and the `Lighter.Lighter`
  notification identity go to HKLM, and each run is logged to
  `%ProgramData%\Lighter\logs\shell.log` (a folder only administrators can change).
- **Per user, from an all-users installation** (the MSI's `ShellRegisterCurrentUser`): registers
  the provisioned package for the current account only; a no-op under SYSTEM.

## `lighter shell uninstall`

Unregisters the package (all users: deprovisions it and removes it for every account), removes
the recorded certificate and any certificate with the friendly name above whose subject is a
Lighter publisher, the classic verbs, the work folders and the state values, then tells Explorer.
Explorer is never restarted. If Explorer (or `dllhost.exe`, the COM surrogate) still has
`lighter_shell_ext.dll` loaded, the loaded file is moved out of the install directory (to
`%TEMP%`), an unloaded copy is put back so the installer can delete it, and the moved file is
deleted at the next restart (administrators) or by the next `lighter shell` command.

## Publisher

The `Publisher` must equal the signing certificate's subject exactly as Windows writes it:
relative names joined by `", "` (comma and one space), attribute types such as `CN`, `O`, `L`,
`S`, `C` in their usual case, and any value holding `, + = " < > # ;` in double quotes, with
embedded quotes doubled: `CN="Lighter, Inc.", O=Lighter, C=US`. Backslash escapes
(`CN=Lighter\, Inc.`) and spaces around values are refused by MakeAppx. `SparseManifest::validate`
applies the same rules (a unit test checks them against the installed MakeAppx), so a bad subject
fails before packing with a message that says why. The certificate made on each PC takes its
subject from the package, so the two always match.

## Consequences of package identity

`lighter.exe` started from the install directory runs with the package identity, which changes
how some Windows features see it:

- Toasts belong to the package's app (`Lighter.ShellExtension_<publisher hash>!Lighter`). Use
  `ToastNotificationManager::CreateToastNotifier()` without an AUMID, or that AUMID. An explicit
  `Lighter.Lighter` is not the process identity; verify toasts and their `Undo`/`Open` buttons
  with the package registered before relying on it.
- `GetCurrentPackageFullName` succeeding is the runtime check that the identity is in place;
  `APPMODEL_ERROR_NO_PACKAGE` (0x80073D54) means the embedded manifest and the registered package
  disagree (publisher, name or application id).
