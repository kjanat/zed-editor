#!/usr/bin/env sh
set -eu

# Downloads a tarball from https://github.com/kjanat/zed-editor/releases and
# unpacks it into ~/.local/. If you'd prefer to do this manually, instructions
# are at https://zed.dev/docs/linux.

main() {
	platform="$(uname -s)"
	arch="$(uname -m)"
	channel="${ZED_CHANNEL:-stable}"
	ZED_VERSION="${ZED_VERSION:-latest}"
	# Use TMPDIR if available (for environments with non-standard temp directories)
	if [ -n "${TMPDIR:-}" ] && [ -d "${TMPDIR}" ]; then
		temp="$(mktemp -d "${TMPDIR}/zed-XXXXXX")"
	else
		temp="$(mktemp -d "/tmp/zed-XXXXXX")"
	fi

	if [ "${platform}" = "Darwin" ]; then
		platform="macos"
	elif [ "${platform}" = "Linux" ]; then
		platform="linux"
	else
		echo "Unsupported platform ${platform}"
		exit 1
	fi

	case "${platform}-${arch}" in
		macos-arm64* | linux-arm64* | linux-aarch64)
			arch="aarch64"
			;;
		macos-x86* | linux-x86*)
			arch="x86_64"
			;;
		*)
			echo "Unsupported platform or architecture"
			exit 1
			;;
	esac

	if command -v curl >/dev/null 2>&1; then
		curl() {
			command curl -fL "$@"
		}
	elif command -v wget >/dev/null 2>&1; then
		curl() {
			wget -O- "$@"
		}
	else
		echo "Could not find 'curl' or 'wget' in your path"
		exit 1
	fi

	"${platform}" "$@"

	[ -L "$HOME/.local/bin/zed" ] || return 0
	zed_command="$(command -v zed || true)"
	if [ "${zed_command}" = "${HOME}/.local/bin/zed" ]; then
		echo "Zed kjanat has been installed. Run with 'zed'"
	else
		echo "To run Zed kjanat from your terminal, add ~/.local/bin to your PATH"
		echo "Run:"

		case "${SHELL}" in
			*zsh)
				echo "   echo 'export PATH=\${HOME}/.local/bin:\$PATH' >> ~/.zshrc"
				echo "   source ~/.zshrc"
				;;
			*fish)
				echo "   fish_add_path -U ${HOME}/.local/bin"
				;;
			*)
				echo "   echo 'export PATH=\${HOME}/.local/bin:\$PATH' >> ~/.bashrc"
				echo "   source ~/.bashrc"
				;;
		esac

		echo "To run Zed now, '~/.local/bin/zed'"
	fi
}

link_cli() {
	mkdir -p "$HOME/.local/bin"
	if [ -e "$HOME/.local/bin/zed" ] && [ ! -L "$HOME/.local/bin/zed" ]; then
		echo "Keeping existing ~/.local/bin/zed. Run this installation with $1." >&2
		return 0
	fi
	ln -sfn "$1" "$HOME/.local/bin/zed"
}

linux() {
	if [ -n "${ZED_BUNDLE_PATH:-}" ]; then
		cp "${ZED_BUNDLE_PATH}" "${temp}/zed-linux-${arch}.tar.gz"
	else
		echo "Downloading Zed kjanat version: ${ZED_VERSION}"
		if [ "${ZED_VERSION}" = "latest" ]; then
			url="https://github.com/kjanat/zed-editor/releases/latest/download/zed-linux-${arch}.tar.gz"
		else
			url="https://github.com/kjanat/zed-editor/releases/download/v${ZED_VERSION#v}/zed-linux-${arch}.tar.gz"
		fi
		curl "${url}" >"${temp}/zed-linux-${arch}.tar.gz"
	fi

	suffix=""
	if [ "${channel}" != "stable" ]; then
		suffix="-${channel}"
	fi

	appid=""
	case "${channel}" in
		stable)
			appid="io.github.kjanat.Zed"
			;;
		nightly)
			appid="io.github.kjanat.ZedNightly"
			;;
		preview)
			appid="io.github.kjanat.ZedPreview"
			;;
		dev)
			appid="io.github.kjanat.ZedDev"
			;;
		*)
			echo "Unknown release channel: ${channel}. Using stable app ID."
			appid="io.github.kjanat.Zed"
			;;
	esac

	# Unpack
	rm -rf "${HOME}/.local/zed-kjanat${suffix}.app"
	mkdir -p "${HOME}/.local/zed-kjanat${suffix}.app"
	tar -xzf "${temp}/zed-linux-${arch}.tar.gz" --strip-components=1 -C "${HOME}/.local/zed-kjanat${suffix}.app" "zed${suffix}.app"

	zed_editor="${HOME}/.local/zed-kjanat${suffix}.app/libexec/zed-editor"
	if [ -f "${zed_editor}" ] && command -v ldd >/dev/null 2>&1; then
		missing="$(ldd "${zed_editor}" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found$/\1/p')"
		if [ -n "${missing}" ]; then
			echo "Warning: your system is missing libraries that Zed needs:"
			echo "${missing}" | sed 's/^/    /'
			echo "Install them with your package manager, or Zed will fail to start."
		fi
	fi

	# Setup ~/.local directories
	mkdir -p "${HOME}/.local/bin" "${HOME}/.local/share/applications"

	# Link the binary
	if [ -f "${HOME}/.local/zed-kjanat${suffix}.app/bin/zed" ]; then
		link_cli "${HOME}/.local/zed-kjanat${suffix}.app/bin/zed"
	else
		# support for versions before 0.139.x.
		link_cli "${HOME}/.local/zed-kjanat${suffix}.app/bin/cli"
	fi

	# Copy .desktop file
	desktop_file_path="${HOME}/.local/share/applications/${appid}.desktop"
	src_dir="${HOME}/.local/zed-kjanat${suffix}.app/share/applications"
	if [ -f "${src_dir}/${appid}.desktop" ]; then
		cp "${src_dir}/${appid}.desktop" "${desktop_file_path}"
	else
		# Earlier fork builds used upstream's desktop ID.
		legacy_id="dev.zed.Zed"
		if [ "$channel" != stable ]; then
			legacy_id="dev.zed.Zed-${appid#io.github.kjanat.Zed}"
		fi
		if [ -f "${src_dir}/${legacy_id}.desktop" ]; then
			cp "${src_dir}/${legacy_id}.desktop" "${desktop_file_path}"
		else
			cp "${src_dir}/zed${suffix}.desktop" "${desktop_file_path}"
		fi
	fi
	sed -i "s|Icon=zed|Icon=${HOME}/.local/zed-kjanat${suffix}.app/share/icons/hicolor/512x512/apps/zed.png|g" "${desktop_file_path}"
	sed -i "s|Exec=zed|Exec=${HOME}/.local/zed-kjanat${suffix}.app/bin/zed|g" "${desktop_file_path}"
}

macos() {
	echo "Downloading Zed kjanat version: ${ZED_VERSION}"
	if [ "${ZED_VERSION}" = "latest" ]; then
		url="https://github.com/kjanat/zed-editor/releases/latest/download/Zed-${arch}.dmg"
	else
		url="https://github.com/kjanat/zed-editor/releases/download/v${ZED_VERSION#v}/Zed-${arch}.dmg"
	fi
	curl "${url}" >"${temp}/Zed-${arch}.dmg"
	hdiutil attach -quiet "${temp}/Zed-${arch}.dmg" -mountpoint "${temp}/mount"
	app="$(
		cd "${temp}/mount/"
		for bundle in *.app; do
			if [ -d "$bundle" ] && [ ! -L "$bundle" ]; then
				printf '%s\n' "$bundle"
				exit 0
			fi
		done
		exit 1
	)"
	echo "Installing ${app}"
	if [ -d "/Applications/${app}" ]; then
		echo "Removing existing ${app}"
		rm -rf "/Applications/${app}"
	fi
	ditto "${temp}/mount/${app}" "/Applications/${app}"
	hdiutil detach -quiet "${temp}/mount"

	mkdir -p "${HOME}/.local/bin"
	# Link the binary
	link_cli "/Applications/${app}/Contents/MacOS/cli"
}

main "$@"
