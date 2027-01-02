#!/usr/bin/env bash
# The release of cmlr: runs on a pushed version tag (see .forgejo/workflows/release.yml), nowhere else.
#
#   scripts/release.sh            build, then publish (needs the tag in GITHUB_REF_NAME and a job token)
#   scripts/release.sh --build    build only (what a rehearsal runs; publishes nothing)
#
# Steps: gates (the tag is vX.Y.Z[-pre], equals the version in Cargo.toml, the commit is on main, the version is not
# published yet), the static musl binaries (.ci/release-build.sh), then the
# Forgejo release of the tag with three assets: one binary per program and SHA256SUMS. There is no image here: the
# deploying side (nixmail) takes the release by checksum and adds the runtime. A published asset is never overwritten.
#
# The credential is the job's own token (GITHUB_TOKEN of the run); it is read from the environment into a header file
# and never appears in an argument list. Nothing here reads a secret of ours.
set -euo pipefail
mode=${1:-publish}

tag=${GITHUB_REF_NAME:?the tag that started the run}
server=${GITHUB_SERVER_URL:?}
repo=${GITHUB_REPOSITORY:?}               # corbet-mail/cmlr
api="$server/api/v1/repos/$repo"
out=${RELEASE_OUT:-$PWD/release-out}

# ---- gates --------------------------------------------------------------------------------------------------
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || { echo "the tag $tag is not vX.Y.Z[-pre]" >&2; exit 2; }
version=${tag#v}
manifest=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -n1)
[[ $manifest == "$version" ]] || { echo "Cargo.toml says $manifest, the tag says $version" >&2; exit 2; }

hdr=$(mktemp)
trap 'rm -f "$hdr" "$hdr.rel"' EXIT
umask 077
if [[ $mode != --build ]]; then
  git fetch --quiet --no-tags origin main
  git merge-base --is-ancestor HEAD FETCH_HEAD || { echo "the tagged commit is not on main" >&2; exit 2; }
  printf 'Authorization: token %s\n' "${GITHUB_TOKEN:?the job token}" > "$hdr"
  # not twice: a published release of the tag stops the run; a draft is what a failed run left behind and is replaced
  code=$(curl -sS -o "$hdr.rel" -w '%{http_code}' -H @"$hdr" "$api/releases/tags/$tag" || true)
  case $code in
    404) ;;
    200) [[ $(jq -r .draft "$hdr.rel") == true ]] || { echo "release $tag is already published: refusing" >&2; exit 2; }
         curl -sS --fail -H @"$hdr" -X DELETE "$api/releases/$(jq -r .id "$hdr.rel")" ;;
    *) echo "cannot read the release of $tag (HTTP $code): refusing" >&2; exit 2 ;;
  esac
  rm -f "$hdr.rel"
fi

# ---- build: the binaries ------------------------------------------------------------------------------------
RELEASE_OUT=$out .ci/release-build.sh
assets=()
for file in "$out"/cmlr-*; do
  assets+=("${file##*/}")
done
echo "built $version"
[[ $mode == --build ]] && exit 0

# ---- publish: a draft release, the assets, then public --------------------------------------------------
prerelease=false; [[ $version == *-* ]] && prerelease=true
id=$(jq -n --arg t "$tag" --argjson p "$prerelease" '{tag_name:$t, name:$t, draft:true, prerelease:$p}' \
  | curl -sS --fail -H @"$hdr" -H 'Content-Type: application/json' -X POST -d @- "$api/releases" | jq -r .id)
for f in "${assets[@]}" SHA256SUMS; do
  curl -sS --fail -H @"$hdr" -X POST -F "attachment=@$out/$f" "$api/releases/$id/assets?name=$f" -o /dev/null
done
curl -sS --fail -H @"$hdr" -H 'Content-Type: application/json' -X PATCH -d '{"draft":false}' "$api/releases/$id" -o /dev/null
echo "published $server/$repo/releases/tag/$tag"
