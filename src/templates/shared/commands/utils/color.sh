# shellcheck shell=bash disable=SC2034
# ANSI color helpers — source this in any dip command:
#   source "${DIP_DIR}/commands/utils/color.sh"

# Colours only where they will be seen as colours: on a terminal, and not
# when the user has asked for none (https://no-color.org).
if [ -t 2 ] && [ -z "${NO_COLOR:-}" ]; then
  RED='\033[0;31m'
  GREEN='\033[0;32m'
  YELLOW='\033[1;33m'
  BLUE='\033[0;34m'
  CYAN='\033[0;36m'
  BOLD='\033[1m'
  NOFORMAT='\033[0m'
else
  RED='' GREEN='' YELLOW='' BLUE='' CYAN='' BOLD='' NOFORMAT=''
fi

# Messages go to stderr. stdout belongs to the command being wrapped:
# `dip run drush sql:dump > dump.sql` must write the dump and nothing else.
msg() {
  echo -e "$*" >&2
}
