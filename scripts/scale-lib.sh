# Shared by the scale-*.sh scripts; sourced, not run. These are load tests:
# they must only ever drive processes they started themselves, on this
# machine's loopback, in a scratch folder of their own.

# Refuse a WORK that exists and is not empty: the scripts delete fixed names
# inside it.
scale_require_empty_work() {
  if [[ -e $WORK ]] && [[ -n $(ls -A "$WORK" 2>/dev/null) ]]; then
    echo "WORK=$WORK is not empty; give an empty or new folder" >&2
    exit 2
  fi
  mkdir -p "$WORK"
}

# Refuse a port something already listens on: our server would fail to
# bind, and the script would then drive whatever answers there.
scale_require_free_port() {
  local port=$1
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
    echo "port $port on 127.0.0.1 is in use; pick another PORT" >&2
    exit 2
  fi
}

# Wait until the process `pid` (which we started to listen on 127.0.0.1:port)
# answers `url`; fail if it exits first or never answers. Checking the
# process is alive closes the race where another server took the port
# between the check above and our bind: ours then exits on the bind error.
scale_wait_ready() {
  local pid=$1 url=$2
  for _ in $(seq 150); do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "the server we started (pid $pid) exited; see its log" >&2
      exit 2
    fi
    curl -sf "$url/v1/ready" >/dev/null && break
    sleep 0.2
  done
  if ! kill -0 "$pid" 2>/dev/null || ! curl -sf "$url/v1/ready" >/dev/null; then
    echo "the server we started (pid $pid) is not answering $url" >&2
    exit 2
  fi
  # Linux: the listening socket must be our process's own.
  if command -v ss >/dev/null && ss -ltnpH 2>/dev/null | grep -q "pid="; then
    local port=${url##*:}
    if ! ss -ltnpH "sport = :$port" 2>/dev/null | grep -q "pid=$pid,"; then
      echo "127.0.0.1:$port is answered by a process other than ours (pid $pid)" >&2
      exit 2
    fi
  fi
}

# A postgres:// URL must name a host on this machine (or a socket).
scale_require_local_postgres() {
  local url=$1 rest host
  [[ -z $url ]] && return 0
  rest=${url#*://}
  rest=${rest#*@}
  if [[ $rest == \[* ]]; then
    host=${rest%%]*}]
  else
    host=${rest%%[:/?]*}
  fi
  case $host in
    127.0.0.1 | localhost | "[::1]" | "") ;;
    *)
      echo "META must be a database on this machine, not $host" >&2
      exit 2
      ;;
  esac
}
