#!/usr/bin/env sh
set -eu

# Uninstalls Zed that was installed using the install.sh script

unlink_cli() {
	# Older installs linked zed directly to the bundled executable.
	if [ "$(readlink "$HOME/.local/bin/zed" || true)" = "$1" ]; then
		rm -f "$HOME/.local/bin/zed"
	fi
	if [ "$(readlink "$HOME/.local/bin/zed-kjanat" || true)" = "$1" ]; then
		rm -f "$HOME/.local/bin/zed-kjanat"
		if [ "$(readlink "$HOME/.local/bin/zed" || true)" = zed-kjanat ]; then
			rm -f "$HOME/.local/bin/zed"
		fi
	fi
}

main() {
	platform="$(uname -s)"
	channel="${ZED_CHANNEL:-stable}"
	case "$channel" in
		stable | nightly | preview | dev) ;;
		*)
			echo "Unknown release channel: $channel" >&2
			exit 1
			;;
	esac

	if [ "$platform" = "Darwin" ]; then
		platform="macos"
	elif [ "$platform" = "Linux" ]; then
		platform="linux"
	else
		echo "Unsupported platform $platform"
		exit 1
	fi

	"$platform"

	echo "Zed kjanat has been uninstalled"
}

linux() {
	suffix=""
	if [ "$channel" != "stable" ]; then
		suffix="-$channel"
	fi

	appid=""
	db_suffix="stable"
	case "$channel" in
		stable)
			appid="io.github.kjanat.Zed"
			db_suffix="stable"
			;;
		nightly)
			appid="io.github.kjanat.ZedNightly"
			db_suffix="nightly"
			;;
		preview)
			appid="io.github.kjanat.ZedPreview"
			db_suffix="preview"
			;;
		dev)
			appid="io.github.kjanat.ZedDev"
			db_suffix="dev"
			;;
	esac

	# In-place updates keep the previous directory but replace its desktop entry.
	legacy="$HOME/.local/zed$suffix.app"
	legacy_id="dev.zed.Zed"
	if [ "$channel" != stable ]; then
		legacy_id="dev.zed.Zed-${appid#io.github.kjanat.Zed}"
	fi
	if [ ! -L "$legacy" ] && [ -f "$legacy/share/applications/$appid.desktop" ] \
		&& [ ! -e "$legacy/share/applications/$legacy_id.desktop" ]; then
		launcher="$HOME/.local/share/applications/$legacy_id.desktop"
		if [ -f "$launcher" ] && grep -Fxq "Exec=$legacy/bin/zed %U" "$launcher"; then
			rm -f "$launcher"
		fi
		unlink_cli "$legacy/bin/zed"
		unlink_cli "$legacy/bin/cli"
		rm -rf "$legacy"
	fi

	# Remove the app directory
	rm -rf "$HOME/.local/zed-kjanat$suffix.app"

	# Remove the binary symlink
	unlink_cli "$HOME/.local/zed-kjanat$suffix.app/bin/zed"
	unlink_cli "$HOME/.local/zed-kjanat$suffix.app/bin/cli"

	# Remove the .desktop file
	rm -f "$HOME/.local/share/applications/${appid}.desktop"

	# Remove socket file
	rm -f "$HOME/.local/share/zed/zed-kjanat-$db_suffix.sock"

	# Preferences, workspaces and remote servers are shared with upstream.
}

macos() {
	app="Zed kjanat.app"
	app_id="io.github.kjanat.Zed"
	case "$channel" in
		nightly)
			app="Zed kjanat Nightly.app"
			app_id="io.github.kjanat.ZedNightly"
			;;
		preview)
			app="Zed kjanat Preview.app"
			app_id="io.github.kjanat.ZedPreview"
			;;
		dev)
			app="Zed kjanat Dev.app"
			app_id="io.github.kjanat.ZedDev"
			;;
	esac

	# The original bundle name is shared with upstream. Check its installed ID.
	legacy="/Applications/Zed${app#Zed kjanat}"
	if [ ! -L "$legacy" ] && [ -f "$legacy/Contents/Info.plist" ] \
		&& [ "$(plutil -extract CFBundleIdentifier raw -o - "$legacy/Contents/Info.plist")" = "$app_id" ]; then
		unlink_cli "$legacy/Contents/MacOS/cli"
		rm -rf "$legacy"
	fi

	# Remove the app bundle
	if [ -d "/Applications/$app" ]; then
		rm -rf "/Applications/$app"
	fi

	unlink_cli "/Applications/$app/Contents/MacOS/cli"

	# Remove app-specific files and directories
	rm -rf "$HOME/Library/Application Support/com.apple.sharedfilelist/com.apple.LSSharedFileList.ApplicationRecentDocuments/$app_id.sfl"*
	rm -rf "$HOME/Library/Caches/$app_id"
	rm -rf "$HOME/Library/HTTPStorages/$app_id"
	rm -rf "$HOME/Library/Preferences/$app_id.plist"
	rm -rf "$HOME/Library/Saved Application State/$app_id.savedState"
}

main "$@"
