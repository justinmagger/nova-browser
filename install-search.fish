#!/usr/bin/env fish
# Installiert Docker Engine, Compose und curl auf CachyOS / Arch Linux.
sudo pacman -S --needed docker docker-compose curl
if test $status -ne 0
    exit 1
end
sudo systemctl enable --now docker.service
