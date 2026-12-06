#!/usr/bin/env bash
#
# scripts/installers/ubuntu-2604.sh: install or upgrade wired-be on Ubuntu
# 26.04 LTS.
#
# Written for exactly that release (its package names, PostgreSQL 18, nginx
# 1.28, certbot 4) and it refuses to run on any other. Another release gets its
# own file next to this one rather than branches in this one.
#
# Run as root. It is idempotent: the first run installs everything, and every
# later run upgrades to the configured git ref and re-applies the
# configuration. The settings of the first run are saved to
# /etc/wired-be/install.conf, so later runs need no arguments.
#
#   WIRED_BASE_URL=https://fedi.example.com \
#   WIRED_LOCAL_DOMAIN=example.com \
#   WIRED_CERTBOT_EMAIL=ops@example.com \
#   CLOUDFLARE_API_TOKEN=... \
#     bash scripts/installers/ubuntu-2604.sh
#
#   wired-be-setup                        # later: upgrade and re-apply
#   wired-be-setup --refresh-cloudflare   # refresh the Cloudflare IP ranges
#
# What it sets up:
#   * swap (when the machine has under 1 GiB), apt packages, a rustup toolchain
#     for an unprivileged build user, and a release build of WIRED_REF;
#   * PostgreSQL: a `wired` role and database reached over the Unix socket with
#     peer authentication, so there is no database password;
#   * /etc/wired-be/wired-be.env (managed, rewritten on every run) and
#     /etc/wired-be/local.env (yours, never touched; it overrides the managed
#     file), and a hardened systemd unit;
#   * nginx as a TLS reverse proxy. wired-be is API-only: nothing but the
#     backend is served, except a static root page that nginx serves at `/`
#     (/var/www/wired-be-root/index.html, rewritten on every run). Peers read
#     an instance's icon from it, so it names ${WIRED_BASE_URL}/favicon.ico (an
#     absolute URL) as the page icon and, when WIRED_ROOT_REDIRECT (or else
#     WIRED_FRONTEND_BASE_URL) is set, sends browsers on to that URL;
#   * with WIRED_FRONTEND=yes, WiredFE in place of that root page: every run
#     fetches WIRED_FRONTEND_REF of WIRED_FRONTEND_REPO, builds it as the build
#     user with the Node.js and pnpm versions its checkout pins (downloaded
#     from nodejs.org and npm, not apt), installs dist/ in /var/www/wired-fe
#     and serves it at `/`. Its icon link is rewritten to the absolute
#     ${WIRED_BASE_URL}/favicon.ico for peers. A failed frontend build is a
#     warning, not a failed install: the previous build, or else the root
#     page, stays;
#   * behind Cloudflare (the default): nginx takes the client address from
#     CF-Connecting-IP, ufw admits 80/443 from Cloudflare's ranges only, and the
#     certificate comes from Let's Encrypt by DNS-01, which works while the
#     record is proxied and SSL mode is Full (strict). A weekly timer refreshes
#     the ranges.
#
# Settings (environment variables; saved for later runs):
#   WIRED_BASE_URL          required  public origin, e.g. https://fedi.example.com
#   WIRED_LOCAL_DOMAIN      optional  handle domain (LOCAL_DOMAIN), see README
#   WIRED_FRONTEND_BASE_URL optional  FRONTEND_BASE_URL; also where the root
#                           page sends browsers when WIRED_ROOT_REDIRECT is unset
#   WIRED_ROOT_REDIRECT     optional  URL the root page sends browsers to (an
#                           http(s):// URL or a /path; no quotes, <, >, ;, {, }
#                           or whitespace)
#   WIRED_FAVICON           optional  path of an icon file (ICO, PNG, SVG, ...)
#                           on this host; copied to /etc/wired-be/favicon.<ext>
#                           and served at /favicon.ico (FAVICON_PATH). Unset
#                           serves the backend's default icon
#   WIRED_INSTANCE_NAME     optional  INSTANCE_NAME; also the root page's name
#   WIRED_CONTACT_EMAIL     optional  CONTACT_EMAIL
#   WIRED_CERTBOT_EMAIL     optional  Let's Encrypt account email
#   WIRED_CLOUDFLARE        yes|no    default yes
#   WIRED_FFMPEG            yes|no    default no (video preview frames)
#   WIRED_REPO              default https://github.com/TheStranjer/wired-be.git
#   WIRED_REF               default master (branch, tag or commit); pin a
#                           commit or tag for a repeatable install
#   WIRED_SWAP_SIZE         default 4G
#   WIRED_FRONTEND          yes|no    default no: serve WiredFE at `/`. Its
#                           sign-in pages are served at WIRED_FRONTEND_BASE_URL,
#                           so point that at a host that serves them
#   WIRED_FRONTEND_REPO     default https://github.com/TheStranjer/wired-fe.git
#   WIRED_FRONTEND_REF      default master (branch, tag or commit)
#   WIRED_FRONTEND_CONFIG   optional  path of a WiredFE build config (its
#                           wired.config.json) on this host; unset builds
#                           {"appName":"WIRED","instances":{"mode":"fixed",
#                           "origin":"${WIRED_BASE_URL}"}}
# One-shot inputs (never saved):
#   CLOUDFLARE_API_TOKEN    Zone:DNS:Edit token for DNS-01; stored for renewals
#                           in /root/.secrets/certbot/cloudflare.ini
#   WIRED_ADMIN_NICKNAME, WIRED_ADMIN_EMAIL
#                           create the first admin once; the generated password
#                           is printed one time
#   WIRED_FORCE_BUILD=yes   rebuild even when the commit has not changed
#   WIRED_PREBUILT=PATH     install this binary instead of building WIRED_REF;
#                           it must be a release build of that commit made on
#                           Ubuntu 26.04 (same glibc), e.g. in a container of
#                           ubuntu-2604.Dockerfile. Skips the Rust toolchain.
#   WIRED_FORCE_FRONTEND_BUILD=yes
#                           rebuild WiredFE even when its commit and config
#                           have not changed
#
set -Eeuo pipefail

CONF_DIR=/etc/wired-be
INSTALL_CONF=$CONF_DIR/install.conf
MANAGED_ENV=$CONF_DIR/wired-be.env
LOCAL_ENV=$CONF_DIR/local.env
BUILD_HOME=/opt/wired-be
SRC=$BUILD_HOME/src
DATA=/var/lib/wired-be
BIN=/usr/local/bin/wired-be
SELF=/usr/local/sbin/wired-be-setup
CF_CREDS=/root/.secrets/certbot/cloudflare.ini
ACME_ROOT=/var/www/wired-be-acme
ROOT_DIR=/var/www/wired-be-root
ROOT_PAGE=$ROOT_DIR/index.html
FE_SRC=$BUILD_HOME/wired-fe
FE_CONFIG=$BUILD_HOME/wired-fe.config.json
FE_STAMP=$BUILD_HOME/wired-fe-built
FE_DIR=/var/www/wired-fe
NGINX_SITE=/etc/nginx/sites-available/wired-be
NGINX_REALIP=/etc/nginx/conf.d/wired-be-cloudflare.conf
NGINX_DEFAULT=/etc/nginx/conf.d/wired-be-default.conf
UNIT=/etc/systemd/system/wired-be.service
LISTEN=127.0.0.1:4000
# This script's own path, resolved before main changes directory; empty when
# it arrives on standard input.
SCRIPT_PATH=$(realpath -e "${BASH_SOURCE[0]:-/nonexistent}" 2>/dev/null || true)
SETTINGS=(WIRED_BASE_URL WIRED_LOCAL_DOMAIN WIRED_FRONTEND_BASE_URL WIRED_ROOT_REDIRECT
  WIRED_INSTANCE_NAME WIRED_CONTACT_EMAIL WIRED_CERTBOT_EMAIL WIRED_CLOUDFLARE
  WIRED_FFMPEG WIRED_REPO WIRED_REF WIRED_SWAP_SIZE WIRED_FAVICON WIRED_FRONTEND
  WIRED_FRONTEND_REPO WIRED_FRONTEND_REF WIRED_FRONTEND_CONFIG)

log() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
info() { printf '    %s\n' "$*"; }
warn() { printf '\033[1;33m    WARN: %s\033[0m\n' "$*"; }
die() {
  printf '\033[1;31m!!! %s\033[0m\n' "$*" >&2
  exit 1
}
trap 'die "Failed at line ${LINENO}: ${BASH_COMMAND}"' ERR

# Dies unless the value $2 of setting $1 is an http(s):// URL or a /path that
# cannot break out of an HTML attribute or an nginx directive: no quotes, <, >,
# ;, {, }, backslash or whitespace. An empty value is fine.
check_url() {
  local pattern=$'^(https?://|/)[^"\'<>;{}\\\\[:space:]]+$'
  if [[ -n $2 && ! $2 =~ $pattern ]]; then
    die "$1 must be an http(s):// URL or a /path without quotes, <, >, ;, {, }, backslashes or whitespace."
  fi
}

# Validates what the root page and the icon are made of, before anything is
# saved or written.
validate_root_settings() {
  check_url WIRED_ROOT_REDIRECT "${WIRED_ROOT_REDIRECT:-}"
  check_url WIRED_FRONTEND_BASE_URL "${WIRED_FRONTEND_BASE_URL:-}"
  if [[ -n ${WIRED_INSTANCE_NAME:-} && $WIRED_INSTANCE_NAME == *[[:cntrl:]]* ]]; then
    die "WIRED_INSTANCE_NAME must not contain control characters or newlines."
  fi
  if [[ -n ${WIRED_FAVICON:-} && ! ( $WIRED_FAVICON == /* && -f $WIRED_FAVICON &&
    -r $WIRED_FAVICON ) ]]; then
    die "WIRED_FAVICON must be the absolute path of a readable file."
  fi
}

# Validates the WiredFE settings, after load_settings applied their defaults.
validate_frontend_settings() {
  [[ $WIRED_FRONTEND == yes || $WIRED_FRONTEND == no ]] || die "WIRED_FRONTEND must be yes or no."
  [[ $WIRED_FRONTEND_REPO =~ ^https://[^[:space:]]+$ ]] ||
    die "WIRED_FRONTEND_REPO must be an https:// git URL."
  [[ $WIRED_FRONTEND_REF =~ ^[A-Za-z0-9._][A-Za-z0-9._/-]*$ ]] ||
    die "WIRED_FRONTEND_REF must be a branch, tag or commit name."
  if [[ -n ${WIRED_FRONTEND_CONFIG:-} && ! ( $WIRED_FRONTEND_CONFIG == /* &&
    -f $WIRED_FRONTEND_CONFIG && -r $WIRED_FRONTEND_CONFIG ) ]]; then
    die "WIRED_FRONTEND_CONFIG must be the absolute path of a readable file."
  fi
  if [[ $WIRED_FRONTEND == yes && -z ${WIRED_FRONTEND_BASE_URL:-} ]]; then
    warn "WIRED_FRONTEND=yes without WIRED_FRONTEND_BASE_URL: wired-be sends sign-in"
    warn "pages to its own origin, which serves WiredFE only at /, so sign-in fails."
  fi
}

# Loads install.conf, lets the environment override it, applies defaults and
# writes the result back, so the next run repeats this one.
load_settings() {
  local key
  declare -A given=()
  for key in "${SETTINGS[@]}"; do
    if [[ -v $key ]]; then given[$key]=${!key}; fi
  done
  if [[ -f $INSTALL_CONF ]]; then
    # shellcheck source=/dev/null
    source "$INSTALL_CONF"
  fi
  for key in "${!given[@]}"; do printf -v "$key" '%s' "${given[$key]}"; done
  : "${WIRED_CLOUDFLARE:=yes}" "${WIRED_FFMPEG:=no}" "${WIRED_SWAP_SIZE:=4G}"
  : "${WIRED_REPO:=https://github.com/TheStranjer/wired-be.git}" "${WIRED_REF:=master}"
  : "${WIRED_FRONTEND:=no}" "${WIRED_FRONTEND_REF:=master}"
  : "${WIRED_FRONTEND_REPO:=https://github.com/TheStranjer/wired-fe.git}"
  [[ -n ${WIRED_BASE_URL:-} ]] || die "Set WIRED_BASE_URL (e.g. https://fedi.example.com)."
  [[ $WIRED_BASE_URL =~ ^https://([a-z0-9.-]+)/?$ ]] ||
    die "WIRED_BASE_URL must be https://<lowercase host> with no port or path."
  HOST=${BASH_REMATCH[1]}
  WIRED_BASE_URL=https://$HOST
  validate_root_settings
  validate_frontend_settings
  install -d -m 0755 "$CONF_DIR"
  {
    echo "# Saved by wired-be-setup; edit and re-run wired-be-setup to apply."
    for key in "${SETTINGS[@]}"; do printf '%s=%q\n' "$key" "${!key:-}"; done
  } >"$INSTALL_CONF.new"
  chmod 0600 "$INSTALL_CONF.new"
  mv -f "$INSTALL_CONF.new" "$INSTALL_CONF"
}

ensure_swap() {
  local swap_kb
  swap_kb=$(awk '/^SwapTotal:/ {print $2}' /proc/meminfo)
  if ((swap_kb >= 1048576)); then return; fi
  log "Adding ${WIRED_SWAP_SIZE} of swap (the release build needs it)"
  if [[ ! -f /swapfile ]]; then
    fallocate -l "$WIRED_SWAP_SIZE" /swapfile
    chmod 0600 /swapfile
    mkswap /swapfile >/dev/null
  fi
  swapon /swapfile 2>/dev/null || true
  grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >>/etc/fstab
}

install_packages() {
  log "Installing packages"
  local packages=(ca-certificates curl git build-essential pkg-config cmake
    postgresql nginx ufw certbot)
  [[ $WIRED_CLOUDFLARE == yes ]] && packages+=(python3-certbot-dns-cloudflare)
  [[ $WIRED_FFMPEG == yes ]] && packages+=(ffmpeg)
  [[ $WIRED_FRONTEND == yes ]] && packages+=(xz-utils)
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends "${packages[@]}" >/dev/null
}

ensure_users() {
  id wired >/dev/null 2>&1 ||
    useradd --system --home-dir "$DATA" --shell /usr/sbin/nologin wired
  id wiredbuild >/dev/null 2>&1 ||
    useradd --system --home-dir "$BUILD_HOME" --create-home --shell /usr/sbin/nologin wiredbuild
  install -d -o wired -g wired -m 0750 "$DATA" "$DATA/uploads" "$DATA/emoji" "$DATA/instance"
}

# Runs a command as the build user with its own toolchain on PATH.
as_build() {
  runuser -u wiredbuild -- env HOME="$BUILD_HOME" \
    PATH="$BUILD_HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin" CARGO_BUILD_JOBS="$(nproc)" "$@"
}

# Installs this script as wired-be-setup: the checkout's copy when the ref has
# one, else the file being run. A rename, never an overwrite, because bash
# reads a running script as it goes.
install_self() {
  local from=$SRC/scripts/installers/ubuntu-2604.sh
  [[ -f $from ]] || from=$SCRIPT_PATH
  [[ -n $from && -f $from && $(realpath "$from") != "$SELF" ]] || return 0
  install -m 0755 "$from" "$SELF.new"
  mv -f "$SELF.new" "$SELF"
}

build() {
  log "Fetching ${WIRED_REPO} @ ${WIRED_REF}"
  if [[ ! -d $SRC/.git ]]; then as_build git clone --quiet "$WIRED_REPO" "$SRC"; fi
  as_build git -C "$SRC" remote set-url origin "$WIRED_REPO"
  as_build git -C "$SRC" fetch --quiet --prune --tags origin
  local commit
  commit=$(as_build git -C "$SRC" rev-parse --verify --quiet "origin/$WIRED_REF^{commit}" ||
    as_build git -C "$SRC" rev-parse --verify "$WIRED_REF^{commit}")
  as_build git -C "$SRC" checkout --quiet --detach "$commit"
  install_self
  info "commit ${commit}"
  if [[ -x $BIN && $(cat "$BUILD_HOME/built-commit" 2>/dev/null) == "$commit" &&
    ${WIRED_FORCE_BUILD:-no} != yes ]]; then
    info "Already built; skipping the build."
    return
  fi
  if [[ -n ${WIRED_PREBUILT:-} ]]; then
    install_prebuilt "$commit"
    return
  fi
  log "Installing the Rust toolchain"
  if [[ -x $BUILD_HOME/.cargo/bin/rustup ]]; then
    as_build rustup update --no-self-update stable >/dev/null
  else
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
      as_build sh -s -- -y --quiet --profile minimal --default-toolchain stable --no-modify-path
  fi
  log "Building wired-be (a first build on one small CPU takes a long while)"
  as_build env -C "$SRC" nice -n 10 cargo build --release --locked
  install -o root -g root -m 0755 "$SRC/target/release/wired-be" "$BIN.new"
  mv -f "$BIN.new" "$BIN"
  echo "$commit" >"$BUILD_HOME/built-commit"
  BUILT=yes
}

# Installs WIRED_PREBUILT as the binary of commit $1. Whoever built it vouches
# for the commit; `--help` (which needs no configuration or database) proves
# it at least loads here, e.g. that it does not want a newer glibc.
install_prebuilt() {
  local commit=$1
  [[ -f $WIRED_PREBUILT ]] || die "WIRED_PREBUILT: no file at ${WIRED_PREBUILT}"
  log "Installing the prebuilt binary ${WIRED_PREBUILT}"
  install -o root -g root -m 0755 "$WIRED_PREBUILT" "$BIN.new"
  if ! "$BIN.new" --help >/dev/null; then
    rm -f "$BIN.new"
    die "The prebuilt binary does not run on this machine (see the error above)."
  fi
  mv -f "$BIN.new" "$BIN"
  echo "$commit" >"$BUILD_HOME/built-commit"
  BUILT=yes
}

# The WiredFE steps below run under `if`, where bash ignores `set -e` and the
# ERR trap, so each step ends in `|| return 1` and none calls die.

# Runs a command as the build user with WiredFE's Node.js and pnpm on PATH.
as_fe() {
  runuser -u wiredbuild -- env HOME="$BUILD_HOME" CI=true \
    PATH="${FE_NODE:-}/bin:${FE_PNPM:-}/bin:/usr/local/bin:/usr/bin:/bin" "$@"
}

# Checks out WIRED_FRONTEND_REF of WIRED_FRONTEND_REPO in $FE_SRC; prints its commit.
fetch_frontend() {
  local commit
  if [[ ! -d $FE_SRC/.git ]]; then
    as_build git clone --quiet "$WIRED_FRONTEND_REPO" "$FE_SRC" || return 1
  fi
  as_build git -C "$FE_SRC" remote set-url origin "$WIRED_FRONTEND_REPO" || return 1
  as_build git -C "$FE_SRC" fetch --quiet --prune --tags origin || return 1
  commit=$(as_build git -C "$FE_SRC" rev-parse --verify --quiet \
    "origin/$WIRED_FRONTEND_REF^{commit}" ||
    as_build git -C "$FE_SRC" rev-parse --verify --quiet "$WIRED_FRONTEND_REF^{commit}") ||
    return 1
  as_build git -C "$FE_SRC" checkout --quiet --force --detach "$commit" || return 1
  printf '%s\n' "$commit"
}

# Writes the WiredFE build config to $FE_CONFIG: a copy of WIRED_FRONTEND_CONFIG,
# or else a build that talks to this instance only.
write_frontend_config() {
  if [[ -n ${WIRED_FRONTEND_CONFIG:-} ]]; then
    cp "$WIRED_FRONTEND_CONFIG" "$FE_CONFIG.new" || return 1
  else
    printf '{"appName":"WIRED","instances":{"mode":"fixed","origin":"%s"}}\n' \
      "$WIRED_BASE_URL" >"$FE_CONFIG.new" || return 1
  fi
  chown wiredbuild:wiredbuild "$FE_CONFIG.new" && chmod 0644 "$FE_CONFIG.new" &&
    mv -f "$FE_CONFIG.new" "$FE_CONFIG"
}

# Sets FE_NODE to the Node.js that $FE_SRC/mise.toml pins, downloading it from
# nodejs.org (checked against SHASUMS256.txt) when missing; removes the others.
frontend_node() {
  local version arch tarball base tmp old
  version=$(sed -n 's/^node *= *"\([0-9.]*\)"$/\1/p' "$FE_SRC/mise.toml")
  [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    warn "No Node.js version pinned in ${FE_SRC}/mise.toml."
    return 1
  }
  case $(uname -m) in
    x86_64) arch=x64 ;;
    aarch64) arch=arm64 ;;
    *) warn "No Node.js build for $(uname -m)." && return 1 ;;
  esac
  FE_NODE=$BUILD_HOME/node-v$version
  if [[ ! -x $FE_NODE/bin/node ]]; then
    log "Installing Node.js ${version} for the WiredFE build"
    tarball=node-v$version-linux-$arch.tar.xz
    base=https://nodejs.org/dist/v$version
    tmp=$(mktemp -d) || return 1
    if ! (cd "$tmp" &&
      curl -fsS --proto '=https' --tlsv1.2 --max-time 600 -O "$base/$tarball" &&
      curl -fsS --proto '=https' --tlsv1.2 --max-time 60 -O "$base/SHASUMS256.txt" &&
      awk -v file="$tarball" '$2 == file' SHASUMS256.txt | sha256sum --check --status &&
      rm -rf "$FE_NODE.new" && install -d "$FE_NODE.new" &&
      tar -xJf "$tarball" -C "$FE_NODE.new" --strip-components=1 --no-same-owner &&
      chown -R root:root "$FE_NODE.new" && mv "$FE_NODE.new" "$FE_NODE"); then
      rm -rf "$tmp" "$FE_NODE.new"
      warn "Could not install Node.js ${version} from ${base}."
      return 1
    fi
    rm -rf "$tmp"
  fi
  for old in "$BUILD_HOME"/node-v*; do
    [[ $old == "$FE_NODE" ]] || rm -rf "$old"
  done
}

# Sets FE_PNPM to the pnpm that $FE_SRC/package.json's packageManager names,
# installing it with npm when missing; removes the others.
frontend_pnpm() {
  local version old
  version=$(sed -n 's/^ *"packageManager": *"pnpm@\([0-9.]*\)[+"].*/\1/p' "$FE_SRC/package.json")
  [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    warn "No pnpm version in the packageManager of ${FE_SRC}/package.json."
    return 1
  }
  FE_PNPM=$BUILD_HOME/pnpm-$version
  if [[ ! -x $FE_PNPM/bin/pnpm ]]; then
    log "Installing pnpm ${version} for the WiredFE build"
    rm -rf "$FE_PNPM.new"
    as_fe npm install --global --prefix "$FE_PNPM.new" --no-audit --no-fund \
      --loglevel=error "pnpm@$version" || return 1
    mv "$FE_PNPM.new" "$FE_PNPM" || return 1
  fi
  for old in "$BUILD_HOME"/pnpm-*; do
    [[ $old == "$FE_PNPM" ]] || rm -rf "$old"
  done
}

# Installs $FE_SRC/dist as $FE_DIR and records the build stamp $1. Peers read
# the icon of the page at `/` (see write_root_page), so its first icon link is
# rewritten to the absolute ${WIRED_BASE_URL}/favicon.ico.
install_frontend() {
  local icon=$WIRED_BASE_URL/favicon.ico
  rm -rf "$FE_DIR.new" "$FE_DIR.old" || return 1
  cp -R "$FE_SRC/dist" "$FE_DIR.new" || return 1
  chown -R root:root "$FE_DIR.new" && chmod -R u=rwX,go=rX "$FE_DIR.new" || return 1
  sed -i "0,/<link rel=\"icon\"[^>]*>/s||<link rel=\"icon\" href=\"${icon}\" />|" \
    "$FE_DIR.new/index.html" || return 1
  grep -qF "<link rel=\"icon\" href=\"${icon}\" />" "$FE_DIR.new/index.html" ||
    warn "WiredFE's index.html has no icon link, so peers will not find ${icon}."
  if [[ -d $FE_DIR ]]; then mv "$FE_DIR" "$FE_DIR.old" || return 1; fi
  mv "$FE_DIR.new" "$FE_DIR" || return 1
  rm -rf "$FE_DIR.old"
  printf '%s\n' "$1" >"$FE_STAMP"
}

# Fetches WiredFE and, unless that commit was already built with this config,
# builds and installs it.
update_frontend() {
  local commit stamp
  log "Fetching ${WIRED_FRONTEND_REPO} @ ${WIRED_FRONTEND_REF}"
  commit=$(fetch_frontend) || return 1
  info "commit ${commit}"
  write_frontend_config || return 1
  stamp="$commit $(sha256sum <"$FE_CONFIG" | cut -d' ' -f1)"
  if [[ -f $FE_DIR/index.html && $(cat "$FE_STAMP" 2>/dev/null) == "$stamp" &&
    ${WIRED_FORCE_FRONTEND_BUILD:-no} != yes ]]; then
    info "Already built; skipping the build."
    return 0
  fi
  frontend_node && frontend_pnpm || return 1
  log "Building WiredFE (a few minutes on one small CPU)"
  as_fe env -C "$FE_SRC" nice -n 10 pnpm install --frozen-lockfile --loglevel=warn || return 1
  as_fe env -C "$FE_SRC" WIRED_CONFIG="$FE_CONFIG" nice -n 10 \
    pnpm exec vite build --logLevel warn || return 1
  install_frontend "$stamp"
}

# With WIRED_FRONTEND=yes, brings WiredFE up to date. A failure only warns, so
# a frontend problem never blocks a backend upgrade: nginx keeps serving the
# previous build, or the root page when there is none (see write_nginx).
build_frontend() {
  [[ $WIRED_FRONTEND == yes ]] || return 0
  if ! update_frontend; then
    warn "The WiredFE update failed (see above); the previous build, if any, stays."
  fi
}

setup_database() {
  log "Preparing PostgreSQL"
  systemctl enable --now postgresql >/dev/null 2>&1
  local psql=(runuser -u postgres -- psql -X -q -t -A -v ON_ERROR_STOP=1)
  [[ $("${psql[@]}" -c "SELECT 1 FROM pg_roles WHERE rolname = 'wired'") == 1 ]] ||
    runuser -u postgres -- createuser wired
  [[ $("${psql[@]}" -c "SELECT 1 FROM pg_database WHERE datname = 'wired'") == 1 ]] ||
    runuser -u postgres -- createdb --owner wired --encoding UTF8 wired
  "${psql[@]}" -d wired -c 'CREATE EXTENSION IF NOT EXISTS citext;
    CREATE EXTENSION IF NOT EXISTS pgcrypto; CREATE EXTENSION IF NOT EXISTS pg_trgm;'
}

# Prints KEY="value" in systemd EnvironmentFile syntax, skipping empty values.
env_line() {
  [[ -n $2 ]] || return 0
  local value=${2//\\/\\\\}
  printf '%s="%s"\n' "$1" "${value//\"/\\\"}"
}

# Copies WIRED_FAVICON to $CONF_DIR/favicon.<ext>, readable by the hardened
# unit, and sets FAVICON_FILE to it (empty without WIRED_FAVICON). The backend
# reads the type from the file's first bytes, so the extension is cosmetic.
# Copies left by an earlier setting are removed.
install_favicon() {
  FAVICON_FILE=
  local target ext old
  if [[ -n ${WIRED_FAVICON:-} ]]; then
    ext=${WIRED_FAVICON##*.}
    ext=${ext,,}
    if [[ $WIRED_FAVICON != *.* || ! $ext =~ ^[a-z0-9]{1,10}$ ]]; then ext=ico; fi
    target=$CONF_DIR/favicon.$ext
    if ! cmp -s "$WIRED_FAVICON" "$target"; then
      log "Installing the favicon ${WIRED_FAVICON}"
      install -o root -g root -m 0644 "$WIRED_FAVICON" "$target.new"
      mv -f "$target.new" "$target"
      CHANGED=yes
    fi
    FAVICON_FILE=$target
  fi
  for old in "$CONF_DIR"/favicon.*; do
    if [[ -e $old && $old != "$FAVICON_FILE" && ! $old -ef ${WIRED_FAVICON:-/nonexistent} ]]; then
      rm -f "$old"
      CHANGED=yes
    fi
  done
}

# Prints $1 with the characters HTML gives meaning to replaced by entities.
html_escape() {
  local text=$1 amp='&amp;' lt='&lt;' gt='&gt;' quot='&quot;' apos='&#39;'
  text=${text//&/"$amp"}
  text=${text//</"$lt"}
  text=${text//>/"$gt"}
  text=${text//\"/"$quot"}
  text=${text//"'"/"$apos"}
  printf '%s' "$text"
}

# Writes the page nginx serves at `/`. Pleroma and Akkoma read a peer's icon
# from the first link[rel=icon] of this page and resolve a relative href
# against the host they asked, so the icon URL is absolute and the page is
# served in place, never redirected. The URLs were validated by
# validate_root_settings; the escaping here is the second line of defence.
write_root_page() {
  local name icon target='' title link='' refresh=''
  name=$(html_escape "${WIRED_INSTANCE_NAME:-$HOST}")
  icon=$(html_escape "$WIRED_BASE_URL/favicon.ico")
  target=${WIRED_ROOT_REDIRECT:-${WIRED_FRONTEND_BASE_URL:-}}
  title=$name
  if [[ -n $target ]]; then
    target=$(html_escape "$target")
    refresh="<meta http-equiv=\"refresh\" content=\"0;url=${target}\">"
    link="<p><a href=\"${target}\">${target}</a></p>"
  fi
  install -d -o root -g root -m 0755 "$ROOT_DIR"
  {
    echo '<!DOCTYPE html>'
    echo '<html lang="en">'
    echo '<head>'
    echo '<meta charset="utf-8">'
    echo "<title>${title}</title>"
    echo "<link rel=\"icon\" href=\"${icon}\">"
    [[ -z $refresh ]] || echo "$refresh"
    echo '</head>'
    echo '<body>'
    echo "<p>${name}</p>"
    [[ -z $link ]] || echo "$link"
    echo '</body>'
    echo '</html>'
  } >"$ROOT_PAGE.new"
  chmod 0644 "$ROOT_PAGE.new"
  mv -f "$ROOT_PAGE.new" "$ROOT_PAGE"
}

write_config() {
  log "Writing ${MANAGED_ENV}"
  local ffmpeg=off
  [[ $WIRED_FFMPEG == yes ]] && ffmpeg=ffmpeg
  {
    echo "# Managed by wired-be-setup and rewritten on every run."
    echo "# Put your own settings in ${LOCAL_ENV}; they override these."
    env_line DATABASE_URL "postgres://wired@localhost/wired?host=/var/run/postgresql"
    env_line BASE_URL "$WIRED_BASE_URL"
    env_line LOCAL_DOMAIN "${WIRED_LOCAL_DOMAIN:-}"
    env_line FRONTEND_BASE_URL "${WIRED_FRONTEND_BASE_URL:-}"
    env_line INSTANCE_NAME "${WIRED_INSTANCE_NAME:-}"
    env_line CONTACT_EMAIL "${WIRED_CONTACT_EMAIL:-}"
    env_line BIND_ADDR "$LISTEN"
    env_line UPLOADS_DIR "$DATA/uploads"
    env_line EMOJI_DIR "$DATA/emoji"
    env_line INSTANCE_DOCS_DIR "$DATA/instance"
    env_line FFMPEG_PATH "$ffmpeg"
    env_line FAVICON_PATH "${FAVICON_FILE:-}"
    env_line TRUST_PROXY_HEADERS true
    env_line TRUSTED_PROXY_HOPS 1
    env_line JOB_CONCURRENCY 2
    env_line MAX_IMAGE_PIXELS 16000000
    env_line RUST_LOG info
  } >"$MANAGED_ENV.new"
  chown root:wired "$MANAGED_ENV.new"
  chmod 0640 "$MANAGED_ENV.new"
  if cmp -s "$MANAGED_ENV.new" "$MANAGED_ENV"; then rm -f "$MANAGED_ENV.new"; else
    mv -f "$MANAGED_ENV.new" "$MANAGED_ENV"
    CHANGED=yes
  fi
  if [[ ! -f $LOCAL_ENV ]]; then
    printf '%s\n' "# Your wired-be settings (see .env.example); they override ${MANAGED_ENV}." \
      "# Restart after editing: systemctl restart wired-be" >"$LOCAL_ENV"
    chown root:wired "$LOCAL_ENV"
    chmod 0640 "$LOCAL_ENV"
  fi
}

write_unit() {
  cat >"$UNIT.new" <<EOF
# Managed by wired-be-setup.
[Unit]
Description=wired-be fediverse server
After=network-online.target postgresql.service
Wants=network-online.target
Requires=postgresql.service

[Service]
Type=simple
User=wired
Group=wired
WorkingDirectory=$DATA
EnvironmentFile=$MANAGED_ENV
EnvironmentFile=-$LOCAL_ENV
ExecStart=$BIN serve
Restart=always
RestartSec=5
TimeoutStopSec=60
LimitNOFILE=65536
MemoryHigh=60%
MemoryMax=75%
UMask=0027
ReadWritePaths=$DATA
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectProc=invisible
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM
CapabilityBoundingSet=
AmbientCapabilities=

[Install]
WantedBy=multi-user.target
EOF
  if cmp -s "$UNIT.new" "$UNIT"; then rm -f "$UNIT.new"; else
    mv -f "$UNIT.new" "$UNIT"
    systemctl daemon-reload
    CHANGED=yes
  fi
}

# Prints Cloudflare's published ranges, one CIDR per line; fails rather than
# returning an empty or malformed list, which would lock every visitor out.
cloudflare_ranges() {
  local ranges
  ranges=$(curl -fsS --max-time 20 https://www.cloudflare.com/ips-v4 &&
    echo && curl -fsS --max-time 20 https://www.cloudflare.com/ips-v6)
  ranges=$(printf '%s\n' "$ranges" | tr -d '\r' | grep -E '^[0-9a-f:.]+/[0-9]+$')
  (($(wc -l <<<"$ranges") >= 10)) || die "Could not read Cloudflare's IP ranges."
  printf '%s\n' "$ranges"
}

setup_firewall() {
  log "Configuring the firewall"
  ufw allow 22/tcp comment ssh >/dev/null
  if [[ $WIRED_CLOUDFLARE != yes ]]; then
    ufw allow 80,443/tcp comment web >/dev/null
  else
    local ranges cidr number source
    ranges=$(cloudflare_ranges)
    while read -r cidr; do
      ufw allow proto tcp from "$cidr" to any port 80,443 comment cloudflare >/dev/null
    done <<<"$ranges"
    # Drop rules for ranges Cloudflare no longer publishes, highest number first.
    ufw status numbered | sed -n 's/^\[ *\([0-9]*\)\].* IN  *\([^ ]*\).*# cloudflare$/\1 \2/p' |
      sort -rn | while read -r number source; do
      grep -qxF "$source" <<<"$ranges" || ufw --force delete "$number" >/dev/null
    done
    {
      echo "# Managed by wired-be-setup: trust CF-Connecting-IP from Cloudflare only."
      while read -r cidr; do echo "set_real_ip_from $cidr;"; done <<<"$ranges"
      echo "real_ip_header CF-Connecting-IP;"
    } >"$NGINX_REALIP"
  fi
  ufw --force enable >/dev/null
  info "$(ufw status | head -1)"
}

write_nginx() {
  local cert=/etc/letsencrypt/live/$HOST
  install -d -m 0755 "$ACME_ROOT"
  [[ $WIRED_CLOUDFLARE == yes ]] || rm -f "$NGINX_REALIP"
  rm -f /etc/nginx/sites-enabled/default
  cat >"$NGINX_DEFAULT" <<'EOF'
# Managed by wired-be-setup: refuse every request for a name we do not serve.
server {
    listen 80 default_server;
    listen [::]:80 default_server;
    server_name _;
    server_tokens off;
    return 444;
}
server {
    listen 443 ssl default_server;
    listen [::]:443 ssl default_server;
    server_name _;
    server_tokens off;
    ssl_reject_handshake on;
}
EOF
  {
    cat <<EOF
# Managed by wired-be-setup and rewritten on every run.
upstream wired_be {
    server $LISTEN;
    keepalive 16;
}
map \$http_upgrade \$wired_be_connection {
    default upgrade;
    ''      '';
}
server {
    listen 80;
    listen [::]:80;
    server_name $HOST;
    server_tokens off;
    location /.well-known/acme-challenge/ { root $ACME_ROOT; }
EOF
    if [[ ! -f $cert/fullchain.pem ]]; then
      echo "    location / { return 503; }"
      echo "}"
    else
      cat <<EOF
    location / { return 301 https://\$host\$request_uri; }
}
server {
    listen 443 ssl;
    listen [::]:443 ssl;
    http2 on;
    server_name $HOST;
    server_tokens off;
    ssl_certificate $cert/fullchain.pem;
    ssl_certificate_key $cert/privkey.pem;
    ssl_protocols TLSv1.2 TLSv1.3;

    # UPLOAD_LIMIT_BYTES (16 MB by default) plus multipart overhead.
    client_max_body_size 20m;

    proxy_http_version 1.1;
    proxy_set_header Host \$host;
    # Overwrite rather than append: one trusted hop (TRUSTED_PROXY_HOPS=1).
    proxy_set_header X-Forwarded-For \$remote_addr;
    proxy_set_header X-Forwarded-Proto \$scheme;
    proxy_set_header Upgrade \$http_upgrade;
    proxy_set_header Connection \$wired_be_connection;
EOF
      if [[ $WIRED_FRONTEND == yes && -f $FE_DIR/index.html ]]; then
        cat <<EOF
    # WiredFE (WIRED_FRONTEND, see build_frontend) at \`/\`: served in place,
    # never redirected, so peers that scrape it for an icon find the absolute
    # icon URL install_frontend wrote. try_files keeps the request in this
    # location instead of re-matching /index.html.
    location = / {
        root $FE_DIR;
        try_files /index.html =404;
        add_header Cache-Control no-cache always;
        add_header X-Content-Type-Options nosniff always;
    }
    # The files the page at \`/\` loads (./wired.<hash>.js, ./images/avi.png);
    # a path WiredFE has no file for still reaches wired-be.
    location ~ "^/(wired\\.[^/]+|images/[^/]+)\$" {
        root $FE_DIR;
        try_files /\$1 @wired_be;
        add_header X-Content-Type-Options nosniff always;
    }
    location @wired_be { proxy_pass http://wired_be; }
EOF
      else
        cat <<EOF
    # The root page (see write_root_page): served in place, never redirected,
    # so peers that scrape it for an icon find its absolute icon URL. try_files
    # keeps the request in this location instead of re-matching /index.html.
    location = / {
        root $ROOT_DIR;
        try_files /index.html =404;
        add_header Cache-Control "public, max-age=300";
    }
EOF
      fi
      cat <<'EOF'
    location /api/v1/streaming {
        proxy_pass http://wired_be;
        proxy_buffering off;
        proxy_read_timeout 1h;
    }
    # No URI on proxy_pass: the request line reaches wired-be unchanged, which
    # HTTP Signatures over (request-target) depend on.
    location / { proxy_pass http://wired_be; }
}
EOF
    fi
  } >"$NGINX_SITE"
  ln -sfn "$NGINX_SITE" /etc/nginx/sites-enabled/wired-be
  nginx -t -q
  systemctl enable --now nginx >/dev/null 2>&1
  systemctl reload nginx
}

obtain_certificate() {
  log "TLS certificate for ${HOST}"
  local email=(--register-unsafely-without-email) auth
  [[ -n ${WIRED_CERTBOT_EMAIL:-} ]] && email=(-m "$WIRED_CERTBOT_EMAIL")
  if [[ $WIRED_CLOUDFLARE == yes ]]; then
    if [[ -n ${CLOUDFLARE_API_TOKEN:-} ]]; then
      install -d -m 0700 "$(dirname "$CF_CREDS")"
      (umask 077 && printf 'dns_cloudflare_api_token = %s\n' "$CLOUDFLARE_API_TOKEN" >"$CF_CREDS")
    fi
    if [[ ! -f $CF_CREDS ]]; then
      warn "No CLOUDFLARE_API_TOKEN given and no ${CF_CREDS}: skipping TLS."
      warn "Re-run with a Zone:DNS:Edit token to finish; nginx answers 503 until then."
      return
    fi
    auth=(--authenticator dns-cloudflare --dns-cloudflare-credentials "$CF_CREDS"
      --dns-cloudflare-propagation-seconds 30)
  else
    auth=(--authenticator webroot --webroot-path "$ACME_ROOT")
  fi
  certbot certonly --non-interactive --agree-tos --keep-until-expiring --quiet \
    --cert-name "$HOST" -d "$HOST" "${email[@]}" "${auth[@]}" \
    --deploy-hook 'systemctl reload nginx'
  systemctl enable --now certbot.timer >/dev/null 2>&1 || true
  info "$(certbot certificates --cert-name "$HOST" 2>/dev/null | grep -m1 'Expiry Date' | xargs)"
}

install_refresh_timer() {
  [[ $WIRED_CLOUDFLARE == yes ]] || return 0
  cat >/etc/systemd/system/wired-be-cloudflare-refresh.service <<EOF
[Unit]
Description=Refresh the Cloudflare IP ranges nginx and ufw trust for wired-be
[Service]
Type=oneshot
ExecStart=$SELF --refresh-cloudflare
EOF
  cat >/etc/systemd/system/wired-be-cloudflare-refresh.timer <<'EOF'
[Unit]
Description=Weekly refresh of Cloudflare IP ranges for wired-be
[Timer]
OnCalendar=weekly
RandomizedDelaySec=6h
Persistent=true
[Install]
WantedBy=timers.target
EOF
  systemctl daemon-reload
  systemctl enable --now wired-be-cloudflare-refresh.timer >/dev/null 2>&1
}

start_service() {
  log "Starting wired-be"
  systemctl enable wired-be >/dev/null 2>&1
  if [[ ${BUILT:-no} == yes || ${CHANGED:-no} == yes ]] || ! systemctl is-active -q wired-be; then
    systemctl restart wired-be
  fi
  local attempt
  for attempt in $(seq 1 60); do
    if curl -fsS -o /dev/null -H "Host: $HOST" "http://$LISTEN/api/v1/instance"; then
      info "Up after ${attempt}s."
      return
    fi
    systemctl is-active -q wired-be || break
    sleep 1
  done
  journalctl -u wired-be -n 40 --no-pager >&2
  die "wired-be did not come up; the log is above."
}

create_admin() {
  [[ -n ${WIRED_ADMIN_NICKNAME:-} ]] || return 0
  [[ ! -e $DATA/.admin-created ]] || {
    info "An admin was already created by this script; skipping."
    return 0
  }
  [[ -n ${WIRED_ADMIN_EMAIL:-} ]] || die "WIRED_ADMIN_NICKNAME needs WIRED_ADMIN_EMAIL."
  log "Creating admin ${WIRED_ADMIN_NICKNAME}"
  local password
  password=$(head -c 24 /dev/urandom | base64 | tr -d '/+=')
  printf '%s\n' "$password" | systemd-run --quiet --pipe --wait --collect \
    --uid=wired --gid=wired -p WorkingDirectory="$DATA" \
    -p EnvironmentFile="$MANAGED_ENV" -p EnvironmentFile=-"$LOCAL_ENV" \
    "$BIN" create-admin --nickname "$WIRED_ADMIN_NICKNAME" \
    --email "$WIRED_ADMIN_EMAIL" --password-stdin
  touch "$DATA/.admin-created"
  local file=/root/wired-be-admin-password
  (umask 077 && printf '%s %s\n' "$WIRED_ADMIN_NICKNAME" "$password" >"$file")
  info "The password is in ${file} (root only). Delete it once you have stored it."
}

smoke_test() {
  log "Smoke test (HTTP status codes; 200 is good)"
  local probe=(-sS -o /dev/null -w '%{http_code}' --max-time 10)
  info "instance: $(curl "${probe[@]}" -H "Host: $HOST" "http://$LISTEN/api/v1/instance")"
  info "nodeinfo: $(curl "${probe[@]}" -H "Host: $HOST" "http://$LISTEN/.well-known/nodeinfo")"
  if [[ -f /etc/letsencrypt/live/$HOST/fullchain.pem ]]; then
    info "via nginx and TLS: $(curl "${probe[@]}" --resolve "$HOST:443:127.0.0.1" \
      "https://$HOST/api/v1/instance")"
  fi
}

refresh_cloudflare() {
  load_settings
  [[ $WIRED_CLOUDFLARE == yes ]] || exit 0
  setup_firewall
  nginx -t -q
  systemctl reload nginx
}

main() {
  [[ $(id -u) == 0 ]] || die "Run as root."
  local release
  release=$(. /etc/os-release && echo "${ID:-}-${VERSION_ID:-}")
  [[ $release == ubuntu-26.04 ]] ||
    die "This installer is for Ubuntu 26.04 only; this machine is ${release}."
  cd /
  case ${1:-} in
    --refresh-cloudflare)
      refresh_cloudflare
      return
      ;;
    -h | --help)
      sed -n '2,/^set -Eeuo/p' "$0" | sed '$d; s/^# \{0,1\}//'
      return
      ;;
    "") ;;
    *) die "Unknown argument: $1 (see --help)" ;;
  esac
  load_settings
  ensure_swap
  install_packages
  ensure_users
  build
  build_frontend
  setup_database
  install_favicon
  write_config
  write_unit
  setup_firewall
  write_root_page
  write_nginx
  obtain_certificate
  write_nginx
  install_refresh_timer
  start_service
  create_admin
  smoke_test
  log "Done: ${WIRED_BASE_URL} (settings in ${INSTALL_CONF}; upgrade with ${SELF})"
}

main "$@"
