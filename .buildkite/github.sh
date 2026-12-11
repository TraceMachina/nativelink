#!/usr/bin/env bash
# Sourced by the nativelink-deploy steps that write to GitHub or GHCR.
set -euo pipefail

repo=TraceMachina/nativelink

# secret NAME: prints a cluster secret, or nothing if this pipeline can't read it.
secret() {
    local value
    value=$(buildkite-agent secret get "$1" 2> /dev/null) || return 0
    printf %s "$value" | buildkite-agent redactor add > /dev/null
    printf %s "$value"
}

# need NAME: a cluster secret, or the step fails.
need() {
    local value
    value=$(secret "$1")
    [[ -n $value ]] || {
        echo "No $1 for this pipeline." >&2
        exit 1
    }
    printf %s "$value"
}

# release_tag TAG: fails unless TAG is a vMAJOR.MINOR.PATCH tag on this build's commit.
release_tag() {
    [[ $1 =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
        echo "Not a release tag (vMAJOR.MINOR.PATCH): '$1'." >&2
        exit 1
    }
    git fetch --no-tags --quiet origin "+refs/tags/$1:refs/tags/$1"
    [[ $(git rev-parse "$1^{commit}") == $(git rev-parse HEAD) ]] || {
        echo "$1 doesn't point at $(git rev-parse HEAD)." >&2
        exit 1
    }
}

# The tracemachina-bot token, fetched once.
bot=
bot_token() {
    [[ -n $bot ]] || bot=$(need GITHUB_BOT_TOKEN)
}

# api ARGS: curl against the GitHub API as the bot.
api() {
    bot_token
    curl -fsS --retry 3 -H "Authorization: Bearer $bot" \
        -H 'Accept: application/vnd.github+json' -H 'X-GitHub-Api-Version: 2022-11-28' "$@"
}

# git_bot ARGS: git with the bot's token as a header, never in a URL or argument list.
git_bot() {
    local auth
    bot_token
    auth=$(printf 'x-access-token:%s' "$bot" | base64 -w0)
    git -c credential.helper= -c "http.https://github.com/.extraheader=AUTHORIZATION: basic $auth" "$@"
}

# sarif_upload FILE [CATEGORY]: uploads FILE to code scanning for this commit on main.
sarif_upload() {
    local file=$1 category=${2:-} sarif
    # As upload-sarif sets it, so each category keeps its alert history.
    sarif=$(jq -c --arg id "${category%/}/" \
        'if $id == "/" then . else .runs[].automationDetails //= {id: $id} end' "$file" | gzip -c | base64 -w0)
    jq -n --arg commit "$(git rev-parse HEAD)" --arg sarif "$sarif" \
        '{commit_sha: $commit, ref: "refs/heads/main", sarif: $sarif}' |
        api -X POST "https://api.github.com/repos/$repo/code-scanning/sarifs" --data @- > /dev/null
}
