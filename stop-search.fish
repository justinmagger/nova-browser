#!/usr/bin/env fish
set -l project_dir (dirname (status filename))
cd "$project_dir/searxng"
sudo docker compose down
