#!/bin/sh
# Removes Lighter.app and what it added outside the bundle:
#   - /usr/local/bin/lighter, when it links into this Lighter.app (or into a Lighter.app that is gone)
#   - ~/Library/Services/Make Lighter.workflow, when it runs this Lighter.app (or a lighter that is gone)
#   - the app's Launch Services and Services menu registration
# Settings and history in ~/Library/Application Support/Lighter and ~/Library/Caches/Lighter are
# kept; the last lines say how to remove them too.
#
# Run it as yourself from the installed copy:
#   /Applications/Lighter.app/Contents/Resources/uninstall.sh
# It asks for an administrator password only when a file it removes needs one.
set -eu

lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
pbs=/System/Library/CoreServices/pbs

say() { printf '%s\n' "$*"; }
fail() {
	printf 'uninstall.sh: %s\n' "$*" >&2
	exit 1
}

# The physical folder of a path's parent, or nothing when it does not exist.
physical_dir() { (cd "$(dirname "$1")" 2>/dev/null && pwd -P) || true; }

if [ "$(id -u)" = 0 ] && [ -n "${SUDO_USER-}" ]; then
	fail "run it without sudo: it removes your own Quick Action and asks for an administrator password itself when needed"
fi

resources=$(cd "$(dirname "$0")" && pwd -P)
app=$(cd "$resources/../.." && pwd -P)
case $app in
*.app) ;;
*) fail "run the copy inside Lighter.app/Contents/Resources ($app is not an app bundle)" ;;
esac
case $app in
*/AppTranslocation/*)
	fail "this copy runs from a temporary read-only location macOS chose (App Translocation); run the installed copy, for example /Applications/Lighter.app/Contents/Resources/uninstall.sh"
	;;
esac
parent=$(dirname "$app")

# Decide how the bundle is removed before anything else is, so a refusal changes nothing.
as_admin=
if [ ! -w "$parent" ]; then
	say "Removing $app needs an administrator password."
	sudo -v || fail "sudo was refused; nothing was removed"
	as_admin=sudo
	# Root can write anywhere except on a read-only volume, such as the Lighter disk image.
	sudo test -w "$parent" ||
		fail "$app is on a read-only volume (the disk image?); run the installed copy, for example /Applications/Lighter.app/Contents/Resources/uninstall.sh"
fi

# /usr/local/bin/lighter from the app's "Install Command Line Tool…".
link=/usr/local/bin/lighter
if [ -L "$link" ]; then
	target=$(readlink "$link")
	case $target in
	/*) ;;
	*) target="/usr/local/bin/$target" ;;
	esac
	target_dir=$(physical_dir "$target")
	remove_link=no
	if [ "$target_dir" = "$app/Contents/MacOS" ]; then
		remove_link=yes
	elif [ ! -e "$target" ]; then
		case $target in
		*/Lighter.app/Contents/MacOS/lighter) remove_link=yes ;;
		esac
	fi
	if [ "$remove_link" = yes ]; then
		if [ -w /usr/local/bin ]; then
			rm -f "$link"
		else
			sudo rm -f "$link"
		fi
		say "Removed $link"
	fi
fi

# The Finder Quick Action `lighter shell install` writes. Its document runs
# '<path to lighter>' --from-shell "$@", XML-escaped.
workflow="$HOME/Library/Services/Make Lighter.workflow"
document="$workflow/Contents/document.wflow"
if [ -f "$document" ]; then
	exe=$(sed -n "s/^[[:space:]]*<string>'\(.*\)' --from-shell .*/\1/p" "$document" | head -n 1 |
		sed -e "s/'\\\\''/'/g" -e 's/&quot;/"/g' -e 's/&lt;/</g' -e 's/&gt;/>/g' -e 's/&amp;/\&/g')
	if [ -n "$exe" ]; then
		if [ "$(physical_dir "$exe")" = "$app/Contents/MacOS" ] || [ ! -e "$exe" ]; then
			rm -rf "$workflow"
			say "Removed Make Lighter from Finder's Quick Actions ($workflow)"
		else
			say "Kept Make Lighter in Finder's Quick Actions: it runs $exe, not this app"
		fi
	fi
fi

if [ -x "$lsregister" ]; then
	"$lsregister" -u "$app" >/dev/null 2>&1 || true
fi
$as_admin rm -rf "$app"
say "Removed $app"
if [ -x "$pbs" ]; then
	"$pbs" -update >/dev/null 2>&1 || true
fi

kept=
for dir in "$HOME/Library/Application Support/Lighter" "$HOME/Library/Caches/Lighter"; do
	if [ -e "$dir" ]; then
		kept="$kept \"$dir\""
	fi
done
if [ -n "$kept" ]; then
	say ""
	say "Your settings, history and plugins are kept. To remove them too:"
	say "  rm -rf$kept"
fi
