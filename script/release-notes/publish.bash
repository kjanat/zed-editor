#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 2 ]]; then
	echo "usage: $0 TAG NOTES.md" >&2
	exit 2
fi

tag="$1"
notes="$2"
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

"${script_dir}/linkify.py" "${notes}"
python3 "${script_dir}/downloads.py" "${tag}" "${notes}"
