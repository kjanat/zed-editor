#!/usr/bin/env sh
set -eu

# Uninstalls Zed that was installed using the install.sh script

unlink_cli() {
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

	if [ "$platform" = "Darwin" ]; then
		platform="macos"
	elif [ "$platform" = "Linux" ]; then
		platform="linux"
	else
		echo "Unsupported platform $platform"
		exit 1
	fi

	"$platform"

	echo "Zed Kjanat has been uninstalled"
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
		*)
			echo "Unknown release channel: ${channel}. Using stable app ID."
			appid="io.github.kjanat.Zed"
			db_suffix="stable"
			;;
	esac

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
	app="Zed Kjanat.app"
	app_id="io.github.kjanat.Zed"
	case "$channel" in
		nightly)
			app="Zed Kjanat Nightly.app"
			app_id="io.github.kjanat.ZedNightly"
			;;
		preview)
			app="Zed Kjanat Preview.app"
			app_id="io.github.kjanat.ZedPreview"
			;;
		dev)
			app="Zed Kjanat Dev.app"
			app_id="io.github.kjanat.ZedDev"
			;;
	esac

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
