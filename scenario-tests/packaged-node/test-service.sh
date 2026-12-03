#!/usr/bin/env bash
# Run as root on a disposable systemd host: test-service.sh NODE_ARCHIVE FIXTURE_DIRECTORY
set -euo pipefail

archive=${1:?provide the packaged node archive}
fixtures=${2:?provide the directory containing alpha.tar and beta.tar}
releases=/opt/isoplane/releases
release="$releases/$(basename "$archive" .tar.gz)"
config=/etc/isoplane/node.toml
state=/var/lib/isoplane

if [[ -e /opt/isoplane || -e /etc/isoplane || -e $state ]]; then
    echo "Run the packaged node journey on a fresh host." >&2
    exit 1
fi
install -d "$releases"
tar -xzf "$archive" -C "$releases"
"$release/install-node.sh" "$release"
trap 'if (( $? != 0 )); then journalctl --no-pager -u isoplaned.service -n 100 >&2; fi' EXIT
systemctl is-enabled --quiet isoplaned.service
cat > "$config" <<'TOML'
owner = "local"
data_dir = "/var/lib/isoplane/state"

[proxy]
listen = "127.0.0.1:18080"

[preparation]
runtimes = "/opt/isoplane/current/runtimes"

[[apps]]
hosts = ["journey.example"]
[apps.manifest]
name = "journey"
TOML

deploy() {
    install -m 0644 "$fixtures/$1.tar" "$state/$1.tar"
    runuser -u isoplane -- /usr/local/bin/isoplaned deploy --config "$config" --app journey --bundle "$state/$1.tar"
}

request() {
    curl --silent --show-error --fail --retry-connrefused --retry 10 --retry-delay 1 --max-time 30 \
        --header 'Host: journey.example' "http://127.0.0.1:18080/$1"
}

expect_beta() {
    local response
    response=$(request "$1")
    if ! jq -es --arg path "/$1" 'length == 1 and .[0].Path == $path' <<< "$response" >/dev/null; then
        echo "Expected beta to report /$1, received: $response" >&2
        return 1
    fi
}

deploy alpha
systemctl start isoplaned.service
initial=$(request initial)
if [[ $initial != alpha:/initial ]]; then
    echo "Expected alpha:/initial from the initial deployment, received: $initial" >&2
    exit 1
fi
invocation=$(systemctl show -p InvocationID --value isoplaned.service)

deploy beta
expect_beta updated
if [[ $(systemctl show -p InvocationID --value isoplaned.service) != "$invocation" ]]; then
    echo "The service restarted during live deployment." >&2
    exit 1
fi

systemctl restart isoplaned.service
expect_beta restored
