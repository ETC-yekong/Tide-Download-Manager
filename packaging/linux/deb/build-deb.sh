#!/usr/bin/env bash
# Build a Debian/Ubuntu .deb for Tide.
#
#   packaging/linux/deb/build-deb.sh                     # amd64, from target/release
#   packaging/linux/deb/build-deb.sh --arch arm64 \
#       --bindir target/aarch64-unknown-linux-gnu/release
#
# Produces target/deb/tide_<version>_<arch>.deb. Uses dpkg-deb when present and
# falls back to assembling the ar archive by hand, so a .deb can be produced on
# a machine that only has binutils and tar.
set -eu
set -o pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../../.." && pwd)
DEB_TEMPLATE_DIR="$SCRIPT_DIR/DEBIAN"

PKG=tide
BINDIR="$REPO_ROOT/target/release"
OUT="$REPO_ROOT/target/deb"
ARCH=''
VERSION=''
STATIC=0
DRY_RUN=0
INCLUDE_GUI=1

say() { printf '%s\n' "$*"; }
warn() { printf '%s: %s\n' "$PKG" "$*" >&2; }
die() { printf '%s: error: %s\n' "$PKG" "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: build-deb.sh [OPTIONS]

  --version VER   Package version (default: from Cargo.toml, e.g. 0.4.0-dev-1)
  --arch ARCH     amd64 | arm64 | armhf | ... (default: dpkg --print-architecture)
  --bindir DIR    Where the release binaries are (default: <repo>/target/release)
  --out DIR       Where to write the .deb (default: <repo>/target/deb)
  --static        Binary is statically linked (musl): drop the libc6 dependency
  --no-gui        Do not ship tide-gui or the .desktop launcher
  --dry-run       Stage the tree but do not build the .deb
  -h, --help      This help
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--version) [ $# -ge 2 ] || die '--version needs a value'; VERSION=$2; shift 2 ;;
		--arch)    [ $# -ge 2 ] || die '--arch needs a value'; ARCH=$2; shift 2 ;;
		--bindir)  [ $# -ge 2 ] || die '--bindir needs a value'; BINDIR=$2; shift 2 ;;
		--out)     [ $# -ge 2 ] || die '--out needs a value'; OUT=$2; shift 2 ;;
		--static)  STATIC=1; shift ;;
		--no-gui)  INCLUDE_GUI=0; shift ;;
		--dry-run) DRY_RUN=1; shift ;;
		-h|--help) usage; exit 0 ;;
		*) die "unknown option: $1 (try --help)" ;;
	esac
done

if [ -z "$VERSION" ]; then
	VERSION=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' \
		"$REPO_ROOT/Cargo.toml" | head -n 1)
	[ -n "$VERSION" ] || die 'could not read the version from Cargo.toml'
	# Debian wants a revision for a local build.
	case "$VERSION" in
		*-*) : ;;
		*) VERSION="$VERSION-1" ;;
	esac
fi

if [ -z "$ARCH" ]; then
	if command -v dpkg >/dev/null 2>&1; then
		ARCH=$(dpkg --print-architecture)
	else
		case "$(uname -m)" in
			x86_64|amd64) ARCH=amd64 ;;
			aarch64|arm64) ARCH=arm64 ;;
			armv7l|armhf) ARCH=armhf ;;
			*) die "unsupported architecture: $(uname -m); pass --arch" ;;
		esac
	fi
fi

[ -d "$BINDIR" ] || die "binary directory not found: $BINDIR
Build first: packaging/scripts/build-release.sh"

for bin in tided tide tide-host; do
	[ -f "$BINDIR/$bin" ] || die "missing $bin in $BINDIR"
done

if [ "$INCLUDE_GUI" -eq 1 ] && [ ! -f "$BINDIR/tide-gui" ]; then
	warn 'tide-gui not found; building a headless package (no launcher)'
	INCLUDE_GUI=0
fi

mkdir -p "$OUT"
OUT=$(CDPATH='' cd -- "$OUT" && pwd)
PKG_ROOT="$OUT/stage/${PKG}_${VERSION}_${ARCH}"

# Everything below is removed and recreated; make sure it really is our own
# staging directory before deleting anything.
case "$PKG_ROOT" in
	"$OUT"/stage/*) : ;;
	*) die "refusing to clean unexpected staging path: $PKG_ROOT" ;;
esac
rm -rf -- "$PKG_ROOT"

say "Staging $PKG $VERSION ($ARCH) in $PKG_ROOT"

install_dir() { mkdir -p -- "$1"; }
put() { # put SRC DEST MODE
	install -D -m "$3" "$1" "$2" || die "failed to install $1"
}

install_dir "$PKG_ROOT/DEBIAN"
install_dir "$PKG_ROOT/usr/bin"
install_dir "$PKG_ROOT/usr/share/applications"
install_dir "$PKG_ROOT/usr/share/icons/hicolor/scalable/apps"
install_dir "$PKG_ROOT/usr/share/mime/packages"
install_dir "$PKG_ROOT/usr/lib/systemd/user"
install_dir "$PKG_ROOT/usr/share/doc/$PKG"

for bin in tided tide tide-host; do
	put "$BINDIR/$bin" "$PKG_ROOT/usr/bin/$bin" 0755
done
if [ "$INCLUDE_GUI" -eq 1 ]; then
	put "$BINDIR/tide-gui" "$PKG_ROOT/usr/bin/tide-gui" 0755
	put "$SCRIPT_DIR/../tide.desktop" "$PKG_ROOT/usr/share/applications/tide.desktop" 0644
fi

put "$SCRIPT_DIR/../tide.svg" \
	"$PKG_ROOT/usr/share/icons/hicolor/scalable/apps/tide.svg" 0644
put "$SCRIPT_DIR/../tide-mime.xml" \
	"$PKG_ROOT/usr/share/mime/packages/tide-mime.xml" 0644

# System package: the daemon lives in /usr/bin, not ~/.local/bin.
awk '
	/^ExecStart=/ { print "ExecStart=/usr/bin/tided"; next }
	{ print }
' "$SCRIPT_DIR/../tide.service" > "$PKG_ROOT/usr/lib/systemd/user/tide.service"
chmod 0644 "$PKG_ROOT/usr/lib/systemd/user/tide.service"

put "$SCRIPT_DIR/copyright" "$PKG_ROOT/usr/share/doc/$PKG/copyright" 0644
for doc in INSTALL.md LINUX.md; do
	if [ -f "$REPO_ROOT/docs/$doc" ]; then
		put "$REPO_ROOT/docs/$doc" "$PKG_ROOT/usr/share/doc/$PKG/$doc" 0644
	fi
done

# --- control --------------------------------------------------------------

INSTALLED_SIZE=$(du -sk "$PKG_ROOT/usr" | cut -f1)
if [ "$STATIC" -eq 1 ]; then
	DEPENDS=''
else
	# rustls + libc: everything else is vendored into the binary. 2.28 is the
	# oldest glibc any supported Ubuntu (22.04 ships 2.35) is likely to need;
	# lower it if you build against an older sysroot.
	DEPENDS='libc6 (>= 2.28)'
fi

sed \
	-e "s|@VERSION@|$VERSION|g" \
	-e "s|@ARCH@|$ARCH|g" \
	-e "s|@INSTALLED_SIZE@|$INSTALLED_SIZE|g" \
	-e "s|@DEPENDS@|$DEPENDS|g" \
	"$DEB_TEMPLATE_DIR/control.in" > "$PKG_ROOT/DEBIAN/control"
if [ -z "$DEPENDS" ]; then
	# An empty Depends: field is a policy violation; drop the line entirely.
	sed -i '/^Depends:[[:space:]]*$/d' "$PKG_ROOT/DEBIAN/control"
fi
chmod 0644 "$PKG_ROOT/DEBIAN/control"

for script in postinst prerm postrm; do
	put "$DEB_TEMPLATE_DIR/$script" "$PKG_ROOT/DEBIAN/$script" 0755
done

# md5sums must list every regular file in the data member, with relative paths.
(
	cd "$PKG_ROOT"
	find usr -type f | LC_ALL=C sort | while IFS= read -r f; do
		md5sum "$f"
	done > DEBIAN/md5sums
)
chmod 0644 "$PKG_ROOT/DEBIAN/md5sums"

# --- build ----------------------------------------------------------------

DEB="$OUT/${PKG}_${VERSION}_${ARCH}.deb"

if [ "$DRY_RUN" -eq 1 ]; then
	say "Dry run: staged tree is ready at $PKG_ROOT"
	say "Would write $DEB"
	exit 0
fi

build_with_dpkg_deb() {
	if dpkg-deb --help 2>&1 | grep -q -- '--root-owner-group'; then
		dpkg-deb --root-owner-group -Zxz --build "$PKG_ROOT" "$DEB"
	elif command -v fakeroot >/dev/null 2>&1; then
		fakeroot dpkg-deb -Zxz --build "$PKG_ROOT" "$DEB"
	else
		warn 'dpkg-deb is too old for --root-owner-group and fakeroot is missing;'
		warn 'the resulting package will carry the build user as file owner'
		dpkg-deb -Zxz --build "$PKG_ROOT" "$DEB"
	fi
}

build_with_ar() {
	say 'dpkg-deb not found; assembling the archive with ar and tar'
	local tmp
	tmp="$OUT/.ar-tmp"
	rm -rf -- "$tmp"
	mkdir -p -- "$tmp"
	printf '2.0\n' > "$tmp/debian-binary"
	# control.tar.gz holds ./control, ./postinst, ... at its root, so it is
	# built from inside DEBIAN/.
	(
		cd "$PKG_ROOT/DEBIAN"
		tar --format=gnu --owner=0 --group=0 --numeric-owner \
			-czf "$tmp/control.tar.gz" ./*
	)
	(
		cd "$PKG_ROOT"
		tar --format=gnu --owner=0 --group=0 --numeric-owner \
			--exclude=./DEBIAN -czf "$tmp/data.tar.gz" ./usr
	)
	rm -f -- "$DEB"
	(
		cd "$tmp"
		ar rc "$DEB" debian-binary control.tar.gz data.tar.gz
	)
	rm -rf -- "$tmp"
}

if command -v dpkg-deb >/dev/null 2>&1; then
	build_with_dpkg_deb
else
	build_with_ar
fi

[ -f "$DEB" ] || die 'the .deb was not produced'
say ''
say "Built $DEB ($(du -h "$DEB" | cut -f1))"
if command -v dpkg-deb >/dev/null 2>&1; then
	dpkg-deb --info "$DEB" | sed 's/^/  /'
	say 'Install with: sudo apt install ./'"$(basename "$DEB")"
else
	ar t "$DEB" | sed 's/^/  member: /'
	say 'Install with: sudo dpkg -i '"$(basename "$DEB")"
fi
say 'Then enable the per-user daemon:'
say '  systemctl --user daemon-reload && systemctl --user enable --now tide.service'
