# Contributing

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):

```
type(optional-scope): description
```

| Type | Use for | Version bump |
|---|---|---|
| `feat` | A new feature | Minor |
| `fix`, `perf` | A bug fix or speed-up | Patch |
| `docs`, `test`, `refactor`, `style`, `build`, `ci`, `chore`, `revert` | Everything else | None by itself |

Useful scopes are the module names, such as `usb`, `http`, `snmp` and `setip`.
Mark a breaking change with `!` before the colon, and explain it in a `BREAKING CHANGE:` footer.

Turn on the check for your clone once:

```
git config core.hooksPath .githooks
```

## Versions

Releases follow [Semantic Versioning](https://semver.org). What counts as the public interface:
commands, options, environment variables and exit codes. The wording of the output may change in
any release.

A breaking change bumps the major version. While the version is `0.x`, it bumps the minor
version instead.

## Releasing

1. Pick the new version from the commits since the last tag.
2. Update `version` in `Cargo.toml`, and run `cargo test` so that `Cargo.lock` follows.
3. Move the "Unreleased" notes in `CHANGELOG.md` under the new version and date.
4. Commit as `chore(release): vX.Y.Z`.
5. Run `git tag -a vX.Y.Z -m vX.Y.Z`, then `git push --follow-tags`.

Pushing the tag makes GitHub Actions run the tests, build static Linux binaries for x86-64
and 64-bit ARM, and publish the release with that version's changelog notes.
