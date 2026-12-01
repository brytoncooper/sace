#!/bin/sh
set -eu

if [ "${1:-}" != "serve" ]; then
    exec sace-server "$@"
fi
shift

data=/var/lib/sace
set -- serve --bind 0.0.0.0:8443 --data-dir "$data" "$@"
for arg do
    case "$arg" in
        --cert|--cert=*|--key|--key=*|--insecure-http)
            exec sace-server "$@"
            ;;
    esac
done

# Persist the local development certificate across container restarts.
# Mount and pass a certificate and key for a networked deployment.
tls="$data/tls"
if [ ! -d "$tls" ]; then
    umask 077
    scratch=$(mktemp -d "$data/.tls.XXXXXX")
    trap 'rm -rf "$scratch"' EXIT
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -days 365 -subj /CN=localhost -addext subjectAltName=DNS:localhost,IP:127.0.0.1 \
        -keyout "$scratch/key.pem" -out "$scratch/cert.pem"
    mv -T -n "$scratch" "$tls"
    rm -rf "$scratch"
    trap - EXIT
fi
exec sace-server "$@" --cert "$tls/cert.pem" --key "$tls/key.pem"
