#!/usr/bin/env fish
set -l project_dir (dirname (status filename))
cd "$project_dir"
./start-search.fish
if test $status -ne 0
    echo "NOVA wird trotzdem gestartet. Suchfunktion benötigt den lokalen Suchdienst."
end
./run.fish
