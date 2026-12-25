#!/usr/bin/env fish
set -l project_dir (dirname (status filename))
cd "$project_dir/searxng"

# Generate a private, persistent SearXNG secret locally instead of shipping one in Git.
if not test -s .env
    set -l secret (od -An -N32 -tx1 /dev/urandom | tr -d ' \n')
    if test -z "$secret"
        echo "Konnte keinen lokalen NOVA-Search-Schlüssel erzeugen. Prüfe od und tr."
        exit 1
    end
    umask 077
    printf 'SEARXNG_SECRET=%s\n' "$secret" > .env
    chmod 600 .env
end

if not type -q docker
    echo "Docker fehlt. Bitte zuerst im Projektordner ./install-search.fish ausführen."
    exit 1
end

if not type -q curl
    echo "curl fehlt. Bitte ./install-search.fish ausführen."
    exit 1
end

if not sudo docker info >/dev/null 2>&1
    echo "Docker-Dienst wird gestartet …"
    sudo systemctl start docker.service
end

sudo docker compose up -d
if test $status -ne 0
    echo "NOVA Search konnte nicht gestartet werden. Prüfe Docker und die Internetverbindung für den ersten Image-Download."
    exit 1
end

set -l ready 0
for attempt in (seq 1 30)
    if curl -fsS http://127.0.0.1:8080/ >/dev/null 2>&1
        set ready 1
        break
    end
    sleep 1
end

if test $ready -eq 1
    echo "NOVA Search ist bereit: http://127.0.0.1:8080"
else
    echo "Der Container läuft, NOVA Search antwortet aber noch nicht. Prüfe: sudo docker logs nova-search"
end
echo "Suchbegriffe in NOVA werden jetzt über deine lokale Suchinstanz verarbeitet."
