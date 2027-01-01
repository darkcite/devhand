#!/bin/zsh
# Removes both apps. Running jobs continue. Your data and settings are yours
# to delete, so this only says where they are.
set -euo pipefail

pkill -x devhand-menu || true
rm -rf ~/Applications/devhand.app ~/Applications/devhand-menu.app

cat <<'DONE'
Removed the devhand apps. What is left, if you want it gone too:

  the "devhand" entry in your MCP client's configuration
  jobs, logs and settings:   rm -r ~/.devhand
  the signing certificate:   security delete-identity -c devhand-local
DONE
