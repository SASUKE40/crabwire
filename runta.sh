#!/bin/sh
# Runs crabwire in a Runta runtime (https://runta.com). Run it again to update; the data stays.
#
#   curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/runta.sh | sh
#
# Installs the Runta CLI when it is missing, and signs in with it when there is a terminal to show the link.
#
# RUNTA_TOKEN         Runta API key; not needed after "runta login"
# RUNTA_NAME          name of the runtime (default: crabwire)
# RUNTA_CPUS          vCPUs of a new runtime (default: 1)
# RUNTA_MEMORY        memory of a new runtime in MiB (default: 1024)
# RUNTA_IDLE_TIMEOUT  lets a new runtime sleep after this many seconds without web requests
#                     (default: never; see docs/RUNTA.md for what stops working)
# RUNTA_WAIT          seconds to wait for the public address (default: 120)
# CRABWIRE_INSTALL_DIR  where a missing Runta CLI goes (default: ~/.local/bin)
# CRABWIRE_VERSION    release to install, such as 0.1.0 (default: the latest)
# CRABWIRE_BASE_URL   replaces https://github.com/SASUKE40/crabwire/releases inside the runtime
#
# Everything is inside one function that the last line calls, so an incomplete download does nothing.

crabwire_runta() {
  set -eu

  port=8870
  program=/usr/local/bin/crabwire
  home=/var/lib/crabwire
  # The Runta CLI that is installed when there is none. The checksums are SHA-512, of the packages on npm.
  cli_version=0.2.26
  cli=runta # how to call it in messages

  say() { printf '%s\n' "$@"; }
  fail() {
    printf 'Crabwire on Runta: %s\n' "$*" >&2
    exit 1
  }
  has() { command -v "$1" >/dev/null 2>&1; }

  # number NAME VALUE
  number() {
    case $2 in
      '' | 0* | *[!0-9]*) fail "$1 must be a whole number above zero." ;;
    esac
  }

  # objects: one line for every innermost JSON object on standard input
  objects() { tr '\n' ' ' | tr '{' '\n' | tr '}' '\n'; }

  # text KEY: the first string value of KEY on standard input
  text() { sed -n "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" | head -n 1; }

  sha512() {
    if has sha512sum; then
      sha512sum <"$1"
    elif has shasum; then
      shasum -a 512 <"$1"
    else
      openssl dgst -sha512 -r <"$1"
    fi | cut -d ' ' -f 1
  }

  tmp=''
  staged=''
  cleanup() {
    [ -z "$staged" ] || rm -f "$staged"
    [ -z "$tmp" ] || rm -rf "$tmp"
  }
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 141' PIPE
  trap 'exit 143' TERM HUP

  # need_runta: puts the Runta CLI in PATH, and installs it when there is none
  need_runta() {
    ! has runta || return 0
    by_hand='Install it with "npm install -g @runta/runta-cli" (Linux) or "brew install runta-dev/tap/runta" (macOS).'
    if [ -n "${CRABWIRE_INSTALL_DIR:-}" ]; then
      dir=$CRABWIRE_INSTALL_DIR
    elif [ -n "${HOME:-}" ]; then
      dir=$HOME/.local/bin
    else
      fail "the runta program is missing. $by_hand"
    fi
    if [ ! -x "$dir/runta" ] || [ -d "$dir/runta" ]; then
      install_runta
    fi
    dir=$(CDPATH='' cd "$dir" && pwd) || fail "could not open $dir"
    PATH=${PATH:-/usr/bin:/bin}:$dir
    export PATH
    cli=$dir/runta
  }

  install_runta() {
    os=$(uname -s)
    arch=$(uname -m)
    if [ "$os" = Darwin ] && [ "$arch" = x86_64 ] &&
      [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
      arch=arm64 # a translated shell on Apple silicon
    fi
    case $os-$arch in
      Linux-x86_64 | Linux-amd64)
        package=runta-linux-x64
        want=cfa9a068d5c013dfdb920bf1175f3ffa6230665e5461ba40ddaedd7a6c9fc0b1b2d0ddb0f53e84259117b90054731e9ca2c9c0df115925b44fed269110ce90f7
        ;;
      Linux-aarch64 | Linux-arm64)
        package=runta-linux-arm64
        want=9c4fad2c9073f8c5be8aa0f59f0152557c301d2cf785796af02d771da2cc6ec0116a4b4c7c4f1982c161780933e01334d2e5f5526302a53454c8dec857a475e5
        ;;
      Darwin-arm64)
        package=runta-darwin-arm64
        want=511336167439a2c5310bef073cbaa6c17f192bc034fe4422ffc828fdc88511ceffc03d0f0384287f2fe275411b308ec2339d9972794949493caf388e580915c4
        ;;
      *) fail "the runta program is missing, and there is no build to install for $os on $arch. $by_hand" ;;
    esac
    has sha512sum || has shasum || has openssl ||
      fail "sha512sum, shasum or openssl is needed to check the Runta CLI. $by_hand"
    say "Installing the Runta CLI ($cli_version)"
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/crabwire-runta.XXXXXX")
    from=https://registry.npmjs.org/$package/-/$package-$cli_version.tgz
    if has curl; then
      curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 -o "$tmp/runta.tgz" "$from"
    else
      wget -q -O "$tmp/runta.tgz" "$from"
    fi || fail "could not download $from"
    got=$(sha512 "$tmp/runta.tgz")
    [ "$got" = "$want" ] ||
      fail "the checksum of $package does not match (expected $want, got $got). The Runta CLI was not installed."
    tar -xzf "$tmp/runta.tgz" -C "$tmp" package/bin/runta || fail "could not unpack $package"
    mkdir -p "$dir" || fail "could not create $dir"
    [ ! -d "$dir/runta" ] || fail "$dir/runta is a directory."
    staged=$(mktemp "$dir/.runta.XXXXXX") || fail "could not write to $dir"
    cat "$tmp/package/bin/runta" >"$staged" || fail "could not write to $dir"
    chmod 755 "$staged"
    RUNTA_NO_UPDATE_CHECK=1 "$staged" --version </dev/null >/dev/null ||
      fail "the Runta CLI does not run on this computer. $by_hand"
    mv -f "$staged" "$dir/runta" || fail "could not write $dir/runta"
    staged=''
    say "Installed the Runta CLI at $dir/runta"
  }

  # sign_in: asks for approval in a browser. The link needs a person, so there has to be a terminal.
  sign_in() {
    if [ -n "${RUNTA_TOKEN:-}" ] || [ ! -t 1 ] || [ ! -t 2 ]; then return 1; fi
    # The Runta CLI saves the sign-in here but does not create the folder.
    if [ -n "${XDG_CONFIG_HOME:-}${HOME:-}" ]; then
      (umask 077 && mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/runta") || true
    fi
    say "Sign in to Runta to go on."
    runta login </dev/null
  }

  # look: sets id and state of the runtime; both are empty when there is none
  look() {
    if ! list=$(runta ps --all --json </dev/null); then
      case $list in
        *MISSING_TOKEN* | *UNAUTHENTICATED*)
          fail "sign in with \"$cli login\", or set RUNTA_TOKEN to a key from https://dashboard.runta.com (Settings, Runta API Keys)."
          ;;
      esac
      message=$(printf '%s' "$list" | objects | text message)
      fail "runta could not list the runtimes: ${message:-no reason given}"
    fi
    pattern=$(printf '%s' "$name" | sed 's/\./\\./g')
    found=$(printf '%s' "$list" | objects | grep "\"name\"[[:space:]]*:[[:space:]]*\"$pattern\"" | head -n 1) || true
    id=$(printf '%s\n' "$found" | text id)
    state=$(printf '%s\n' "$found" | text status)
  }

  # inside COMMAND...: runs a command in the runtime. No secret may be in it: other processes can see it.
  inside() { runta exec --json=false "$name" -- "$@" </dev/null; }

  # fetch URL
  fetch() {
    if has curl; then
      curl -fsS --max-time 10 "$1"
    else
      wget -q -T 10 -O - "$1"
    fi 2>/dev/null
  }

  # What runs in the runtime. Arguments: program, home, public address, version, base address.
  setup() {
    cat <<'SETUP'
set -eu
program=$1 home=$2 url=$3 version=$4 base=${5:-https://github.com/SASUKE40/crabwire/releases}
fail() {
  printf 'Crabwire on Runta: %s\n' "$*" >&2
  exit 1
}
umask 022
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Program
case $version in
  latest) from=${base%/}/latest/download ;;
  *) from=${base%/}/download/v${version#v} ;;
esac
if command -v curl >/dev/null 2>&1; then
  curl -fsSL --retry 3 -o "$tmp/install.sh" "$from/install.sh"
else
  wget -q -O "$tmp/install.sh" "$from/install.sh"
fi || fail "could not download $from/install.sh"
CRABWIRE_VERSION=$version CRABWIRE_BASE_URL=$base CRABWIRE_INSTALL_DIR=${program%/*} \
  sh "$tmp/install.sh" >/dev/null

# Instance. Made here and not by "up", which would write its first sign-in link to the log.
umask 077
mkdir -p "$home"
chmod 700 "$home"
[ -e "$home/config/crabwire.yaml" ] || "$program" init --dir "$home" >/dev/null
sed -e '/^CRABWIRE_HOST=/d' -e '/^CRABWIRE_PUBLIC_URL=/d' "$home/.env" >"$home/.env.new"
printf 'CRABWIRE_HOST=0.0.0.0\nCRABWIRE_PUBLIC_URL=%s\n' "$url" >>"$home/.env.new"
# All callers come through the gateway of the runtime, which names them in X-Forwarded-For. Keep a choice of the owner.
if ! grep -q '^CRABWIRE_TRUSTED_PROXIES=' "$home/.env.new" && ! grep -q '^trusted_proxies:' "$home/config/crabwire.yaml"; then
  echo 'CRABWIRE_TRUSTED_PROXIES=169.254.254.1' >>"$home/.env.new"
fi
mv -f "$home/.env.new" "$home/.env"

# Service
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  {
    printf '[Unit]\nDescription=Crabwire server\nWants=network-online.target\nAfter=network-online.target\n'
    printf 'StartLimitIntervalSec=0\n\n[Service]\nExecStart=%s up --dir %s\n' "$program" "$home"
    # Certificates that Runta sets for commands; a service does not inherit them.
    value=''
    for name in SSL_CERT_FILE SSL_CERT_DIR; do
      eval "value=\${$name:-}"
      case $value in
        '' | *[!A-Za-z0-9/._:-]*) ;;
        *) printf 'Environment=%s=%s\n' "$name" "$value" ;;
      esac
    done
    printf 'Restart=always\nRestartSec=3\nUMask=0077\n\n[Install]\nWantedBy=multi-user.target\n'
  } >"$tmp/unit"
  chmod 644 "$tmp/unit"
  mv -f "$tmp/unit" /etc/systemd/system/crabwire.service
  systemctl daemon-reload
  systemctl enable --quiet crabwire.service
  systemctl restart crabwire.service
  echo systemd
else
  pid=$(cat "$home/run.pid" 2>/dev/null || true)
  # After a boot the number can belong to another process.
  ours() { [ -n "$pid" ] && tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline" | grep -q "$home/run.sh"; }
  if ours; then
    kill "$pid"
    left=20
    while ours; do
      left=$((left - 1))
      [ "$left" -gt 0 ] || fail "the running Crabwire does not stop."
      sleep 1
    done
  fi
  cat >"$home/run.sh" <<'RUN'
#!/bin/sh
# Keeps crabwire running in a runtime without systemd. Arguments: program, home.
cd "$2" || exit 1
echo $$ >run.pid
child=
trap 'trap "" TERM INT; [ -z "$child" ] || { kill "$child"; wait "$child"; }; rm -f run.pid; exit 0' TERM INT
while :; do
  "$1" up --dir "$2" &
  child=$!
  wait "$child"
  child=
  sleep 3
done
RUN
  detach=
  if command -v setsid >/dev/null 2>&1; then detach=setsid; fi
  nohup $detach sh "$home/run.sh" "$program" "$home" >"$home/crabwire.log" 2>&1 </dev/null &
  echo script
fi
SETUP
  }

  # Settings
  name=${RUNTA_NAME:-crabwire}
  case $name in
    -* | *[!A-Za-z0-9._-]*) fail "RUNTA_NAME can hold letters, digits, dots, hyphens and underscores." ;;
  esac
  cpus=${RUNTA_CPUS:-1}
  memory=${RUNTA_MEMORY:-1024}
  idle=${RUNTA_IDLE_TIMEOUT:-}
  patience=${RUNTA_WAIT:-120}
  version=${CRABWIRE_VERSION:-latest}
  number RUNTA_CPUS "$cpus"
  number RUNTA_MEMORY "$memory"
  number RUNTA_WAIT "$patience"
  [ -z "$idle" ] || number RUNTA_IDLE_TIMEOUT "$idle"
  case $version in
    *[!0-9A-Za-z.+-]*) fail "CRABWIRE_VERSION is not a version number." ;;
  esac

  # Runta
  has curl || has wget || fail "curl or wget is needed."
  need_runta
  export RUNTA_NO_UPDATE_CHECK=1
  case $(runta ps --all --json </dev/null 2>/dev/null || true) in
    *MISSING_TOKEN* | *UNAUTHENTICATED*) sign_in || true ;; # look says what to do when it did not work
  esac
  look

  # Runtime
  if [ -z "$id" ]; then
    say "Creating the runtime $name ($cpus vCPU, $memory MiB)"
    set -- --name "$name" --cpus "$cpus" --memory "$memory" --publish "$port/https"
    [ -z "$idle" ] || set -- "$@" --idle-mode suspend-and-wakeup --idle-timeout "$idle"
    runta run --json=false "$@" --wait </dev/null >/dev/null ||
      fail "the runtime is not ready. If \"$cli ps -a\" lists it, run this script again."
  else
    say "Using the runtime $name ($state)"
    [ -z "$idle" ] || say "RUNTA_IDLE_TIMEOUT is ignored: it works for new runtimes only."
    left=60
    while [ "$state" = creating ] && [ "$left" -gt 0 ]; do
      sleep 3
      left=$((left - 1))
      look
    done
    case $state in
      running) ;;
      shutdown) runta boot --json=false "$name" --wait </dev/null >/dev/null || fail "the runtime does not boot." ;;
      paused | suspended)
        runta resume --json=false "$name" --wait </dev/null >/dev/null || fail "the runtime does not resume."
        ;;
      *) fail "the runtime is in the state \"${state:-gone}\". See: $cli inspect $name" ;;
    esac
  fi

  # Address
  published() {
    runta ports ls --json "$name" </dev/null | objects |
      grep -E "\"runtime_port\"[[:space:]]*:[[:space:]]*$port([^0-9]|\$)"
  }
  entry=$(published) || {
    runta ports add --json=false "$name" "$port" --protocol https </dev/null >/dev/null ||
      fail "port $port could not be published."
    entry=$(published) || fail "runta does not list port $port of the runtime."
  }
  [ "$(printf '%s\n' "$entry" | text protocol)" = https ] ||
    fail "port $port is published without HTTPS. Run \"$cli ports rm $name $port\", then this script again."
  url=$(printf '%s\n' "$entry" | text url)
  if [ -z "$url" ]; then
    look
    url=https://$port-$id.runta.dev
  fi
  url=${url%/}
  case $url in
    *[!A-Za-z0-9.:/-]*) fail "runta gave an unusable address: $url" ;;
    https://?*) ;;
    *) fail "runta gave an unusable address: $url" ;;
  esac

  # crabwire
  say "Installing Crabwire ($version)"
  user=$(inside id -u) || fail "runta exec does not work with the runtime $name."
  sudo=''
  [ "$user" = 0 ] || sudo='sudo -nE'
  # shellcheck disable=SC2086 # two words or none
  service=$(inside $sudo sh -c "$(setup)" sh "$program" "$home" "$url" "$version" "${CRABWIRE_BASE_URL:-}") ||
    fail "Crabwire could not be set up. The runtime is still there; run this script again, or remove it with: $cli rm $name"

  say "Waiting for $url"
  end=$(($(date +%s) + patience))
  until health=$(fetch "$url/healthz") && running=$(printf '%s' "$health" | objects | text version) && [ -n "$running" ]; do
    if [ "$(date +%s)" -ge "$end" ]; then
      say "" "Last lines of the log:" >&2
      if [ "$service" = systemd ]; then
        # shellcheck disable=SC2086
        inside $sudo journalctl --unit crabwire --lines 20 --no-pager --output cat >&2 || true
      else
        # shellcheck disable=SC2086
        inside $sudo tail -n 20 "$home/crabwire.log" >&2 || true
      fi
      say "" >&2
      fail "$url/healthz does not answer after $patience seconds."
    fi
    sleep 2
  done

  login="$cli exec $name --${sudo:+ sudo} crabwire login-link --dir $home"
  say "" "Crabwire $running is running." ""
  say "MCP address: $url/mcp"
  # shellcheck disable=SC2086
  link=$(inside $sudo "$program" login-link --dir "$home") || fail "no sign-in link. Try again with: $login"
  say "Sign in:     $link"
  say "" "The link works once, for five minutes. For a new one:" "  $login"
  say "" "Paste this into each of your agents:" ""
  say "  Connect to my Crabwire: add the MCP server $url/mcp and sign in. If only I can add it, tell me where in your settings. Then call crabwire_guide, run setup_test and read your inbox. My other agents will write to you there."
  if [ "$service" != systemd ]; then
    say "" "This runtime has no systemd: after \"$cli shutdown\" and \"$cli boot\", run this script again to start Crabwire."
  fi
}

crabwire_runta
