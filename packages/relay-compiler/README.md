# @palindrom615/relay-compiler

Fork of the Relay compiler (based on relay-compiler 21.0.1) with a
**Kotlin language target** for
[jetpack-compose-relay](https://github.com/palindrom615/jetpack-compose-relay).
Upstream documentation: https://relay.dev/docs/next/guides/compiler/

This is a single npm package containing per-platform binaries
(`linux-x64/relay`, `linux-arm64/relay`, `macos-x64/relay`,
`macos-arm64/relay`, `win-x64/relay.exe`), mirroring the upstream
`relay-compiler` package layout: `cli.js` is a shim that spawns the
binary for the current platform (resolved by `index.js`).

## Kotlin usage

In `relay.config.json`:

```json
{
  "src": "./src",
  "schema": "./schema.graphql",
  "language": "kotlin",
  "kotlinPackage": "io.example.generated",
  "customScalarTypes": { "DateTime": "kotlin.String" }
}
```

Artifacts are emitted as `<Name>.graphql.kt` next to the documents
(or into `artifactDirectory`), plus one `RelaySchemaTypes.kt` with
the schema's enums/input objects. Generated types implement the
jetpack-compose-relay runtime contracts (`RelayQuery`/`RelayMutation`/
`RelaySubscription`/`RelayFragment`, `RelayVariables`, fragment `_Key`
refs, `<Name>_parse` snapshot parsers); the artifact object carries
the runtime node as `nodeJson`, parsed lazily via the runtime's
`RelayArtifactJson`.

Optional config: `"kotlinComposeImmutable": true` annotates generated
data classes with `@androidx.compose.runtime.Immutable`.

## Assembling and publishing (maintainers)

Platform binaries are build artifacts and are **not committed**.
The fork's GitHub Actions workflow
(`.github/workflows/kotlin-npm-publish.yml`) builds the matrix
(linux-x64, linux-arm64, macos-arm64, macos-x64, win-x64), assembles
this package, and publishes on `kotlin-v*` tags.

Manual assembly:

```sh
# 1. Build (per platform, e.g. linux-x64):
cd compiler && cargo build --release -p relay
#    -> compiler/target/release/relay

# 2. Stage binaries as <artifacts>/<platform>/relay[.exe], then:
packages/relay-compiler/scripts/assemble.sh <artifacts-dir>

# 3. Verify the tarball contents, then publish:
cd packages/relay-compiler
npm pack --dry-run
npm publish --access public
```

Versioning: `<upstream-version>-kotlin.<n>` (e.g. `21.0.1-kotlin.1`),
a semver prerelease of the upstream version this fork is based on.
