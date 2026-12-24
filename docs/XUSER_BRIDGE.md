# BMCBL XUser Bridge

The bridge supports managed Xbox accounts in compatible Windows x64 Win32 GDK Minecraft builds.
BMCBL remains responsible for account management and legitimate Microsoft/Xbox sign-in;
BLoader handles the verified game session and its in-process user lifecycle.

## Compatibility and capabilities

- BMCBL lets users sign in, save, switch, revalidate and remove multiple managed Xbox accounts.
  The Windows system account retains the official sign-in path.
- Profiles, gamer pictures, presence, friends and achievements have been restored in tested Windows
  Win32 GDK game sessions. Availability remains subject to the game version, account permissions
  and service connectivity; this is not a claim of compatibility with every build or service.
- Compatible running managed instances can receive an account revalidation or update from BMCBL.
  Save and leave the current world before switching accounts. Restart the game when switching
  between the Windows system and managed sign-in providers.
- The managed game-session path is not available for UWP/AppContainer or Linux/Proton.

## Responsibilities and lifetime

BMCBL owns the selected account, validates the authorized session for the current game, manages
the account catalog and selects the GDK player's data directory. BLoader owns the associated
in-process session, user lifecycle and asynchronous result ownership. It is not an account issuer,
a complete replacement for Microsoft's runtime, or a service authorization provider.

Without an eligible managed session, normal official sign-in remains available. When an account
is revalidated or changed, the current game connection is checked before accepting the update.
Previous user handles and pending operations remain associated with that user; they must not
be reassigned to the next user. The connection is retired when the game exits.

Custom cloud saves are controlled separately and use the user's explicitly configured storage.
See [Custom cloud saves](CLOUD_SAVES.md) for the storage provider and backup boundary.

## Security and validation

Use only accounts and game instances you are authorized to access. Sensitive sign-in material
must not be published through command lines, ordinary configuration files, Mod APIs or diagnostics.
The local communication and identity checks reduce avoidable exposure; native mods share the game
address space and are not a security sandbox. Install only trusted mods.

Validation requires real game runs with separate test accounts: the system sign-in path,
managed account identity and online features, switching after leaving a world, revalidation,
failure reporting and restart. A successful build or launch log is not proof that every Xbox
service or Minecraft version works.

See the [Chinese architecture and regression guide](xuser-auth-architecture.md) and
[Runtime architecture](ARCHITECTURE.md).
