#!/bin/sh
set -eu

if [ "$#" -eq 0 ]; then
	set -- biliup server --bind 0.0.0.0 --auth
elif [ "${1#-}" != "$1" ]; then
	set -- biliup "$@"
else
	case "$1" in
		login|renew|upload|append|show|edit|comments|reply|dump-flv|download|server|season|user|node|list|help)
			set -- biliup "$@"
			;;
		biliup|/usr/local/bin/biliup)
			;;
		*)
			if ! command -v "$1" >/dev/null 2>&1; then
				set -- biliup "$@"
			fi
			;;
	esac
fi

if [ "$(id -u)" = "0" ]; then
	if [ -d /opt ]; then
		find /opt \( ! -user biliup -o ! -group biliup \) -exec chown -h biliup:biliup {} + 2>/dev/null || true
	fi
	exec gosu biliup "$@"
fi

exec "$@"
