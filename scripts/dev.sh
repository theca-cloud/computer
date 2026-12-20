#!/usr/bin/env sh
# Starts the test server's database and writes .env. Idempotent. Start over:
# scripts/dev.sh --down; rm -rf data/ .env
# --down stops this checkout's services (data/ and .env stay): do it in a worktree before
# `git worktree remove`.
set -eu
cd "$(dirname "$0")/.."

# A worktree has services of its own: the compose file's fixed `name:` would make it act on
# the main checkout's containers (theca/computer#140). Its project is theca-computer-<folder>,
# written to .env on the first run; the main checkout (or a folder outside git) keeps the
# compose file's name. Worked out before anything else, so --down never reaches the main
# checkout's containers, whatever .env holds.
project=$(sed -n 's/^COMPOSE_PROJECT_NAME=//p' .env 2>/dev/null || true)
if [ -z "$project" ]; then
    # --git-dir is the worktree's own folder in .git/worktrees/, --git-common-dir the main one
    dirs=$(git rev-parse --path-format=absolute --git-dir --git-common-dir 2>/dev/null || true)
    if [ -n "$dirs" ] && [ "$(echo "$dirs" | sed -n 1p)" != "$(echo "$dirs" | sed -n 2p)" ]; then
        project=theca-computer-$(basename "$PWD")
    fi
fi
[ -z "$project" ] || export COMPOSE_PROJECT_NAME=$project
# The containers writing data/ run as the developer, so data/ can be removed without sudo.
host_user=$(id -u):$(id -g)
export HOST_USER=$host_user

if [ "${1:-}" = --down ]; then
    docker compose down
    exit 0
fi

# Host ports bound by a container, running or not: a stopped worktree's services keep theirs.
ids=$(docker ps -aq)
bound=" "
if [ -n "$ids" ]; then
    # (unquoted on purpose: one argument per container id)
    bound=" $(docker inspect --format '{{range $p, $b := .HostConfig.PortBindings}}{{range $b}}{{.HostPort}} {{end}}{{end}}' $ids | tr '\n' ' ') "
fi

# A host port: the one .env has, else `default` or the next free one (another
# project, core's dev Postgres, a stopped worktree's services, may hold it), kept
# in .env from then on.
port() {
    value=$(sed -n "s/^$1=//p" .env 2>/dev/null || true)
    if [ -z "$value" ]; then
        value=$2
        while nc -z 127.0.0.1 "$value" 2>/dev/null || [ "${bound#*" $value "}" != "$bound" ]; do
            value=$((value + 1))
        done
    fi
    echo "$value"
}
postgres_port=$(port POSTGRES_PORT 5432)
glitchtip_port=$(port GLITCHTIP_PORT 8000)
# The tests' GlitchTip token is kept from one run to the next (a new one is made only when it
# stopped working).
glitchtip_token=$(sed -n 's/^GLITCHTIP_TOKEN=//p' .env 2>/dev/null || true)

if [ -f .env ]; then
    password=$(sed -n 's/^POSTGRES_PASSWORD=//p' .env)
elif [ -d data/postgres ]; then
    echo "data/postgres exists but .env is missing: its password is lost. Run: rm -rf data/" >&2
    exit 1
else
    password=$(openssl rand -hex 24)
fi
{
    echo "# Written by scripts/dev.sh. The port: edit it here, then run it again."
    [ -z "$project" ] || echo "COMPOSE_PROJECT_NAME=$project"
    cat <<ENV
HOST_USER=$host_user
POSTGRES_PORT=$postgres_port
POSTGRES_PASSWORD=$password
# The end-to-end tests create a database per test on this server.
DATABASE_URL=postgres://theca:$password@localhost:$postgres_port/theca
# The error tracker for the error reports' tests (GlitchTip, its account's token below).
GLITCHTIP_PORT=$glitchtip_port
GLITCHTIP_URL=http://localhost:$glitchtip_port
ENV
} > .env

# A data/ made by a container that ran as root or as postgres (before HOST_USER) is the
# developer's from now on: stop the services, hand it over (the Postgres image is the one
# compose uses, so it is here already), and start as usual. The data is kept. A folder the
# developer can't read is another owner's too: find's error counts.
if [ -d data ] && [ -n "$(find data ! -user "$(id -u)" 2>&1 | head -n 1)" ]; then
    docker compose down
    docker run --rm -v "$PWD/data:/data" --entrypoint chown postgres:18 -R "$host_user" /data
fi
mkdir -p data/postgres

# GlitchTip keeps its data in a database of its own, which must exist before it starts
docker compose up -d --wait postgres
docker compose exec -T postgres psql -U theca -d theca -qAt -c "SELECT 1 FROM pg_database WHERE datname = 'glitchtip'" | grep -q 1 ||
    docker compose exec -T postgres psql -U theca -d theca -q -c "CREATE DATABASE glitchtip"
docker compose up -d --wait
token=$(GLITCHTIP_URL=http://localhost:$glitchtip_port GLITCHTIP_TOKEN=$glitchtip_token scripts/glitchtip.sh)
printf 'GLITCHTIP_TOKEN=%s\n' "$token" >> .env
echo "Postgres is up on $postgres_port, GlitchTip on $glitchtip_port; .env written"
