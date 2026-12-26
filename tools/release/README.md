# Publishing a release

## Protect version tags before the first release

A repository administrator must activate a **tag** ruleset before pushing a release
tag. Include `refs/tags/v*`, leave exclusions and bypass actors empty, and enable
both **Restrict updates** and **Restrict deletions**. Tag creation must remain
available to the maintainer who releases a tested commit from `main`.

List tag rulesets with an account that can inspect bypass actors.

```sh
gh api -X GET 'repos/0cwa/collie-whistle/rulesets?includes_parents=true' --paginate \
  --jq '.[] | select(.target == "tag") | [.id, .name, .enforcement]'
```

Set `RULESET_ID` to the repository ruleset ID and check the policy. The command
must print `true`. An empty list, a missing field or a failed check leaves the
prerequisite unverified.

```sh
gh api -X GET "repos/0cwa/collie-whistle/rulesets/$RULESET_ID" |
  jq -e '
    .target == "tag" and .enforcement == "active" and
    .conditions.ref_name.include == ["refs/tags/v*"] and
    .conditions.ref_name.exclude == [] and .bypass_actors == [] and
    ([.rules[].type] | contains(["update", "deletion"]))'
```

The workflow serializes runs per tag and checks the remote commit before and
after publishing. Another writer can still move or delete an unprotected tag
between a check and a write. A failure after publication cannot undo a public
release. GitHub immutable releases can additionally protect published assets and
tags, but their protection starts only when a draft becomes public. Git tag
rules also leave GHCR permissions unchanged. Limit package write access to
trusted publishers to avoid concurrent changes to the image tag.

Give the Release workflow exclusive control of the draft and its assets during
verification and promotion. Keep other workflows and maintainers from editing
them until the run finishes. GitHub handles asset reads and the request to
publish the draft by ID as separate operations. A concurrent edit can therefore
publish different bytes before the final check detects the change.

## Verify or retry

A manual Release run builds and checks artifacts without publishing. For a
release, the tag must equal `v` followed by the version in `Cargo.toml`.
If the first GHCR image is private, arrange public package visibility and rerun
the failed job. Preserve the original build artifacts. A retry can publish a
complete matching draft and verify an existing public release. Investigate any
conflicting image, incomplete draft or mismatched asset before retrying.
