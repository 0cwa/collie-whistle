#!/usr/bin/env bash
# Run only in the tag workflow. The two jobs have separate write permissions.
set -euo pipefail
export GH_REPO=0cwa/collie-whistle
image=ghcr.io/$GH_REPO
tag=$GITHUB_REF_NAME
[[ $GITHUB_REF_TYPE == tag && $tag =~ ^v[0-9A-Za-z.-]{1,127}$ ]]
ref=$image:$tag
cd dist
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export DOCKER_CONFIG=$work/docker
mkdir "$DOCKER_CONFIG"

check_ref() {
    # Git advertises both the object and the peeled commit for annotated tags.
    local refs commit
    refs=$(git ls-remote --exit-code "https://github.com/$GH_REPO.git" "refs/tags/$tag" "refs/tags/$tag^{}")
    commit=$(awk -v ref="refs/tags/$tag" '
        $2 == ref {sha=$1}
        $2 == ref "^{}" {peeled=$1}
        END {if (sha) print peeled ? peeled : sha}
    ' <<<"$refs")
    if [[ $commit != "$GITHUB_SHA" ]]; then
        echo "Refusing release: tag changed" >&2
        exit 1
    fi
}

check_tag() {
    local base
    base=$(gh api "repos/$GH_REPO/compare/$GITHUB_SHA...main" --jq .merge_base_commit.sha)
    [[ $base == "$GITHUB_SHA" ]] || { echo "Tested commit is outside main" >&2; exit 1; }
    check_ref
}

archives=("collie-whistle-$tag-linux-"{amd64,arm64}.tar.gz)
sha256sum "${archives[@]}" > SHA256SUMS
cat "${archives[@]/%/.sha256}" | cmp - SHA256SUMS
for arch in amd64 arm64; do
    bundle=collie-whistle-$tag-linux-$arch
    tar -xOzf "$bundle.tar.gz" "$bundle/collie-whistle" | sha256sum | cut -d' ' -f1 | cmp - "$arch.binary.sha256"
done

# The by-tag endpoint excludes drafts. Resolve exactly one release ID so a
# retry can promote a complete draft without editing a different release.
find_release() {
    gh api --paginate "repos/$GH_REPO/releases" |
        jq -s --arg tag "$tag" '
            [.[][] | select(.tag_name == $tag)] |
            if length > 1 then error("multiple releases for tag") else .[0] end'
}

verify_downloads() {
    local metadata=$1 dir file asset
    dir=$(mktemp -d "$work/download.XXXXXX")
    jq -e --arg tag "$tag" '.tag_name == $tag and (.assets | length) == 3' <<<"$metadata"
    for file in SHA256SUMS "${archives[@]}"; do
        asset=$(jq -er --arg file "$file" '
            .assets[] | select(.name == $file and .state == "uploaded") | .id' <<<"$metadata")
        [[ $asset =~ ^[0-9]+$ ]]
        gh api -H 'Accept: application/octet-stream' "repos/$GH_REPO/releases/assets/$asset" > "$dir/$file"
        cmp "$file" "$dir/$file"
    done
    (cd "$dir" && sha256sum -c SHA256SUMS)
}

check_tag

declare -A digests
check_index() {
    jq -e --arg amd "${digests[amd64]}" --arg arm "${digests[arm64]}" '
        [.manifests[] | [.platform.os, .platform.architecture, .digest]] | sort ==
        [["linux", "amd64", $amd], ["linux", "arm64", $arm]]'
}

verify_binary() {
    local client=$1 arch=$2 source=$3 container
    container=$("$client" create --platform "linux/$arch" "$source")
    "$client" cp "$container:/collie-whistle" "$work/$arch"
    "$client" rm "$container"
    sha256sum "$work/$arch" | cut -d' ' -f1 | cmp - "$arch.binary.sha256"
}

if [[ $1 == image ]]; then
    release=$(find_release)
    if [[ $release != null ]]; then
        verify_downloads "$release"
    fi
    echo "$GH_TOKEN" | docker login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
    for arch in amd64 arm64; do
        sha256sum "$arch.image.tar" | cmp - "$arch.image.tar.sha256"
        docker load -i "$arch.image.tar"
        local_image="collie-whistle:$arch"
        test "$(docker inspect --format '{{.Os}}/{{.Architecture}}' "$local_image")" = "linux/$arch"
        test "$(docker inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$local_image")" = "$GITHUB_SHA"
        verify_binary docker "$arch" "$local_image"
        stage="$image:stage-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$arch"
        docker tag "$local_image" "$stage"
        check_tag
        docker push --platform "linux/$arch" "$stage" | tee "$work/push.log"
        digest=$(awk '/digest: sha256:/ {print $3}' "$work/push.log")
        [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]
        digests[$arch]=$digest
        echo "$arch=$digest" >> "$GITHUB_OUTPUT"
    done

    # Only an explicit MANIFEST_UNKNOWN permits creation. Authentication,
    # transport and registry errors must never be treated as a missing tag.
    bearer=$(curl -fsS -u "$GITHUB_ACTOR:$GH_TOKEN" \
        "https://ghcr.io/token?service=ghcr.io&scope=repository:$GH_REPO:pull" | jq -er .token)
    status=$(curl -sS -o "$work/index" -w '%{http_code}' \
        -H "Authorization: Bearer $bearer" \
        -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json' \
        "https://ghcr.io/v2/$GH_REPO/manifests/$tag")
    case $status in
        200) check_index < "$work/index" ;;
        404)
            jq -e '.errors[0].code == "MANIFEST_UNKNOWN"' "$work/index"
            check_tag
            docker buildx imagetools create -t "$ref" \
                "$image@${digests[amd64]}" "$image@${digests[arm64]}"
            ;;
        *) echo "Cannot verify $ref (HTTP $status)" >&2; exit 1 ;;
    esac
    check_ref
    docker buildx imagetools inspect --raw "$ref" | check_index
    exit 0
fi

[[ $1 == release ]]
digests[amd64]=$AMD64_DIGEST
digests[arm64]=$ARM64_DIGEST
# Fresh runner and empty configuration. Never use the job token for these pulls.
anonymous() {
    env -i PATH="$PATH" HOME="$work" DOCKER_CONFIG="$DOCKER_CONFIG" docker "$@"
}
if ! anonymous buildx imagetools inspect --raw "$ref" | check_index; then
    echo "Verify public GHCR visibility and rerun the failed job. No release created." >&2
    exit 1
fi
for arch in amd64 arm64; do
    source="$image@${digests[$arch]}"
    anonymous pull --platform "linux/$arch" "$source"
    verify_binary anonymous "$arch" "$source"
done

release=$(find_release)
if [[ $release == null ]]; then
    check_tag
    flags=()
    if [[ $tag == *-* ]]; then flags+=(--prerelease); fi
    gh release create "$tag" --draft --verify-tag --target "$GITHUB_SHA" "${flags[@]}" \
        --title "Collie Whistle $tag" \
        --notes "Static Linux binaries for amd64 and arm64. Verify downloads against SHA256SUMS. Container image: $ref" \
        "${archives[@]}" SHA256SUMS
    release=$(find_release)
    jq -e '.draft == true' <<<"$release"
fi
verify_downloads "$release"

id=$(jq -er .id <<<"$release")
[[ $id =~ ^[0-9]+$ ]]
if jq -e '.draft == true' <<<"$release"; then
    target=$(jq -er .target_commitish <<<"$release")
    # Older drafts may name main instead of the full commit.
    if [[ $target == main ]]; then
        target=$(gh api "repos/$GH_REPO/commits/main" --jq .sha)
    fi
    [[ $target == "$GITHUB_SHA" ]] || { echo "Draft targets a different commit" >&2; exit 1; }
    check_tag
    gh api -X PATCH "repos/$GH_REPO/releases/$id" -F draft=false --silent
    check_ref
fi

# A successful write or an authenticated draft download does not prove that
# the release is public. Recheck the same ID and assets after promotion.
published=$(curl -qfsSL "https://api.github.com/repos/$GH_REPO/releases/tags/$tag")
jq -e --argjson id "$id" '.id == $id and .draft == false and .published_at != null' <<<"$published"
verify_downloads "$published"
check_ref
