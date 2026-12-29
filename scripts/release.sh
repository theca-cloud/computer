#!/usr/bin/env sh
# Releases `dev` into `prod` (or a hotfix already on `prod`): merges with
# --no-ff, bumps the version in Cargo.toml / package.json, prepends the release
# to CHANGELOG.md (git-cliff, cliff.toml), writes the release's client state for
# the upgrade test, commits it all as the version (`1.2.3`), and fast-forwards
# `dev`. A project with no `dev` is released from
# its own branch (`prod` or `main`), with no merge. Never pushes, and runs no
# checks: with Woodpecker, the pipeline of the version commit on `prod` does,
# then publishes and creates the tag, so this script makes none. With no
# `.woodpecker/` nothing else can, and it tags the commit itself.
#
# A version that has no tag is taken as never shipped (its pipeline went red; this
# script can't tell that from one still running, `/release` checks that): the next run
# takes the same version again (or a higher one), and replaces its section of
# the changelog.
#
# The version comes from the Conventional Commits on `dev` (cliff.toml's [bump]),
# except 1.0.0: going to 1.0.0 is a decision, so it is never automatic.
#   scripts/release.sh            the next version, from the commits
#   scripts/release.sh 1.0.0      that version
#   scripts/release.sh --dry-run  show the version and the changelog only
#
# The workflow's, plus the check of GitHub's tests (ADR 0005) and the release's
# client state. Woodpecker, once the version commit on `prod` passed its checks,
# mirrors it to GitHub with the version's tag, which builds the packages and the
# release (.github/workflows/release.yml).
set -eu
cd "$(dirname "$0")/.."

# `back`, when set, is the branch a stop gives back: the release is waiting on prod, which it
# holds, and nothing is merged yet.
back=
die() {
    [ -z "$back" ] || git checkout -q "$back" || echo "could not give $back back" >&2
    echo "$1" >&2
    exit 1
}
command -v git-cliff >/dev/null 2>&1 || die "git-cliff is missing (brew install git-cliff)"
dry=
next=
for arg in "$@"; do
    case "$arg" in
    --dry-run) dry=1 ;;
    *) next=$arg ;;
    esac
done

branch=$(git branch --show-current)
has_dev=
if git rev-parse -q --verify refs/heads/dev >/dev/null ||
    git rev-parse -q --verify refs/remotes/origin/dev >/dev/null; then
    has_dev=1
fi
if [ -z "$dry" ]; then # a dry run only reads: any branch, any tree
    if [ -n "$has_dev" ]; then
        case "$branch" in
        dev | prod) ;; # prod: a hotfix squashed into prod
        *) die "releases start from dev (or prod, for a hotfix)" ;;
        esac
    else
        case "$branch" in
        prod | main) ;;
        *) die "releases start from prod or main" ;;
        esac
    fi
    [ -z "$(git status --porcelain)" ] || die "commit or stash your changes first"
fi
# Not quiet: a tag that differs from origin's, or a refused approval, must say what it is.
if git remote | grep -qx origin; then
    fetched=$(git fetch --tags origin 2>&1) || die "git fetch failed:
$fetched"
fi

# Another session may have pushed since: a branch that is only behind origin's is
# fast-forwarded. One that also has commits of its own stops here, for a hand to merge
# origin's: a rebase would rewrite commits that other branches hold, and drop an unpushed
# release's version commit.
sync() {
    git rev-parse -q --verify "refs/remotes/origin/$1" >/dev/null || return 0
    [ "$(git rev-list --count "$1..origin/$1")" != 0 ] || return 0
    # A hotfix doesn't ship dev: one that diverged is merged after, not before.
    if [ "$1" = dev ] && [ "$branch" = prod ] && [ "$(git rev-list --count "origin/$1..$1")" != 0 ]; then
        return 0
    fi
    [ "$(git rev-list --count "origin/$1..$1")" = 0 ] ||
        die "$1 and origin/$1 have diverged: git merge origin/$1 on $1 (never a rebase), then release again"
    if [ "$1" = "$(git branch --show-current)" ]; then
        git merge -q --ff-only "origin/$1"
    else
        git fetch -q . "origin/$1:$1"
    fi
}
# A release from dev syncs prod once it holds it: git won't fetch into a branch that
# another worktree has checked out.
if [ -z "$dry" ]; then
    if git rev-parse -q --verify refs/heads/dev >/dev/null; then sync dev; fi
    if [ "$branch" != dev ]; then sync "$branch"; fi
fi

# A commit on prod that dev lacks (a hotfix whose release went red) would ship without its
# changelog line, and the version read on dev would be the old one.
if [ "$branch" = dev ]; then
    for p in refs/heads/prod refs/remotes/origin/prod; do
        git rev-parse -q --verify "$p" >/dev/null || continue
        git merge-base --is-ancestor "$p" dev ||
            die "prod has commits dev lacks (a hotfix): git merge prod on dev, then release again"
        break
    done
fi

if [ -f Cargo.toml ]; then
    current=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
elif [ -f package.json ]; then
    current=$(node -p "require('./package.json').version") # any indentation
else
    die "no Cargo.toml or package.json: adapt this script"
fi

given=$next
if [ -z "$next" ]; then
    if git tag --list '[0-9]*.*.*' | grep -q .; then
        next=$(git cliff --bumped-version)
        [ "$next" != 1.0.0 ] || die "1.0.0 is your call: scripts/release.sh 1.0.0"
    else
        next=$current # the first release: the version the manifest already has
    fi
fi
echo "$next" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+' || die "not a version: $next"
git rev-parse -q --verify "refs/tags/$next" >/dev/null && die "$next is already released"

# The versions committed since the last tag that have none: their pipelines never finished,
# so their changelog sections are replaced by this release's.
last=$(git tag --list '[0-9]*.*.*' --sort=-v:refname | head -n 1)
refs=HEAD
if [ -n "$has_dev" ]; then
    refs=
    for r in prod dev; do
        git rev-parse -q --verify "refs/heads/$r" >/dev/null && refs="$refs $r"
    done
fi
untagged=" "
# shellcheck disable=SC2086 # one word per ref
# `--`: a dev/ or prod/ folder would otherwise make git refuse the word as ambiguous.
for v in $(git log --format=%s $refs ${last:+--not "$last"} -- | grep -Ex '[0-9]+\.[0-9]+\.[0-9]+' || true); do
    git rev-parse -q --verify "refs/tags/$v" >/dev/null || untagged="$untagged$v "
done
# A red version chosen by hand (scripts/release.sh 0.5.0) stays: git-cliff alone would
# propose a lower one than the manifest already holds.
case "$untagged" in
*" $current "*)
    if [ -z "$given" ] && [ "$(printf '%s\n%s\n' "$next" "$current" | sort -V | tail -n 1)" = "$current" ]; then
        next=$current
    fi
    ;;
esac

# The changelog section, written now: dev's commits aren't on prod until the merge.
changes=$(mktemp)
git cliff --unreleased --tag "$next" --strip header >"$changes"

if [ -n "$dry" ]; then
    echo "Next version: $next (now $current)"
    cat "$changes"
    exit 0
fi

# macOS, Windows and Linux arm64 are tested on GitHub, from the mirrored dev
# (ADR 0005): its latest test run there must have passed, on a commit of dev
# with nothing since but what GitHub skips (docs-only commits aren't mirrored).
# A hotfix from prod isn't checked: its code isn't on dev.
if [ "$branch" = dev ]; then
    command -v gh >/dev/null 2>&1 || die "gh is missing (brew install gh, gh auth login)"
    run=$(gh run list -R theca-cloud/computer -w test.yml -b dev -L 1 \
        --json status,conclusion,headSha,url --jq '.[0] // empty | "\(.status) \(.conclusion) \(.headSha) \(.url)"')
    case "$run" in
    "completed success "*) ;;
    *) die "GitHub's latest test run on dev didn't pass: ${run:-none}" ;;
    esac
    tested=$(echo "$run" | cut -d' ' -f3)
    git merge-base --is-ancestor "$tested" dev 2>/dev/null || die "GitHub tested $tested, not on dev: push dev, wait for its run"
    untested=$(git diff --name-only "$tested" dev | grep -Ev '\.md$|^LICENSE$|^\.gitignore$|^cliff\.toml$|^scripts/release\.sh$' || true)
    [ -z "$untested" ] || die "dev changed since GitHub's tests ($tested): push dev, wait for its run"
    echo "GitHub's tests passed: $run"
fi

# Another session holds prod for the minute of its own release or hotfix: three tries, a
# minute apart. Nothing is merged or changed before this succeeds.
take_prod() {
    for try in 1 2 3; do
        git checkout -q prod && return 0
        [ "$try" = 3 ] || sleep 60
    done
    git worktree list >&2
    die "could not check out prod after three tries; nothing was released"
}

if [ "$branch" = dev ]; then
    held=$(git rev-parse -q --verify refs/heads/prod ||
        git rev-parse -q --verify refs/remotes/origin/prod || true)
    take_prod
    back=dev
    # The wait can be long: another session may have released meanwhile. A tag can't tell,
    # since a release with a pipeline has none yet.
    if [ "$(git rev-parse -q --verify HEAD || true)" != "$held" ]; then
        die "prod moved while waiting for it: nothing was released, release again"
    fi
    sync prod
    back=
    git merge -q --no-ff --no-commit dev >/dev/null || die "merge conflict: resolve it, or git merge --abort"
fi

if [ -f Cargo.toml ]; then
    sed -i.bak "s/^version = \"$current\"$/version = \"$next\"/" Cargo.toml
    rm Cargo.toml.bak
    cargo update -q --workspace
fi
if [ -f package.json ]; then
    npm version "$next" --no-git-tag-version --allow-same-version >/dev/null
fi
if [ -f CHANGELOG.md ] && [ "$untagged" != " " ]; then
    awk -v gone="$untagged" '
        /^## / { v = $0; sub(/^## \[/, "", v); sub(/\].*/, "", v); skip = index(gone, " " v " ") > 0 }
        !skip' CHANGELOG.md >"$changes.old"
    cat "$changes.old" >CHANGELOG.md
    rm -f "$changes.old"
    git add CHANGELOG.md
fi
if [ -s "$changes" ]; then # empty when only skipped commits (chore, test...)
    [ -f CHANGELOG.md ] || printf '# Changelog\n\n' >CHANGELOG.md
    { head -n 2 CHANGELOG.md; cat "$changes"; echo; tail -n +3 CHANGELOG.md; } >"$changes.new"
    mv "$changes.new" CHANGELOG.md
    git add CHANGELOG.md
fi
rm -f "$changes"

# The release's client state, written by this tree and read back by every later
# one (tests/upgrade.rs): committed with the version, never edited after.
THECA_FILL_OUT="$PWD/tests/upgrade/$next" cargo test -q --test upgrade fill -- --ignored >/dev/null ||
    die "the upgrade test's fill failed: git merge --abort, or git reset --hard, then fix it on dev"
git add "tests/upgrade/$next"

git add -u
# A release taken again after a red run may change no file.
git commit -q --allow-empty -m "$next"
tagged=
if [ ! -d .woodpecker ]; then # nothing else would make the tag
    git tag -a "$next" -m "$next"
    tagged=" $next"
fi
if [ -z "$has_dev" ]; then
    echo "Released $next. Push: git push --atomic origin $branch$tagged"
elif [ "$branch" = dev ]; then
    git checkout -q dev
    git merge -q --ff-only prod
    echo "Released $next. Push: git push --atomic origin prod prod:dev$tagged"
else
    git checkout -q dev
    echo "Released $next on prod. Push: git push --atomic origin prod$tagged"
    echo "Then bring it into dev: git merge prod, and push dev"
fi
# What neither pipeline does (ci/README.md, The repositories and the channels).
cat <<AFTER

Once GitHub's release run has published $next:
  1. packages.theca.rs: on chapter.li, \`theca-packages/pull.sh $next\` (then \`docker compose\` needs nothing). Within three hours of the tag: the store job waits for the Windows installer it serves.
  2. A channel job that failed is re-run alone (\`gh run rerun <run> --job <id>\`); the release stays.
  3. theca.rs/computer: bump COMPUTER_VERSION in saas to $next, then deploy.
  4. winget, a package's first version: submit the winget-manifests artifact of the run by hand; the Store's too (Partner Center, the installer at https://packages.theca.rs/windows/$next/theca-$next-windows-x86_64.exe), then set the repository variable STORE_LISTED to true.
  5. Announce $next on Discord (https://discord.gg/JBTfacSm4G), once the steps above are done: what changed, from the release's notes.
AFTER
