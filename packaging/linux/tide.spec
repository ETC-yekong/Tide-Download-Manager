# RPM spec for Tide. Targets Fedora 39+/RHEL 9+ (anything with rust 1.80 and
# systemd user units).
#
#   rpmbuild -ta tide-0.4.0.tar.gz          # from a git archive tarball
#   spectool -g -R tide.spec && rpmbuild -ba tide.spec
#
# The build needs the crates.io dependencies. Fedora's Koji builders have no
# network, so a real Fedora package is produced with `rust2rpm` (which expands
# the dependency tree into `rust-*-devel` BuildRequires) or from an upstream
# tarball that ships `vendor/` plus a `.cargo/config.toml` enabling source
# replacement. For a local `rpmbuild` with network access the plain `cargo
# build` below fetches what it needs.

# Placeholder from Cargo.toml [workspace.package]; replace with the real
# upstream before publishing (it is both the URL and Source0).
%global giturl  https://example.invalid/tide
%global shortname tide

# Binaries are stripped by the release profile (strip = "symbols") and built
# with panic=abort, so there is nothing for rpm's debuginfo extractor to do.
%global debug_package %{nil}

# systemd-rpm-macros provides %{_userunitdir} on Fedora; keep a fallback so the
# spec still builds on derivatives that lack it.
%{!?_userunitdir:%global _userunitdir %{_prefix}/lib/systemd/user}

Name:           tide
Version:        0.4.0
Release:        1%{?dist}
Summary:        Multi-threaded, resumable download manager

License:        MIT
URL:            %{giturl}
Source0:        %{giturl}/archive/v%{version}/%{name}-%{version}.tar.gz

BuildRequires:  cargo >= 1.80
BuildRequires:  rust >= 1.80
BuildRequires:  gcc
BuildRequires:  systemd-rpm-macros
Requires:       glibc

# The daemon and CLI only need libc at runtime; the GUI is Wayland-native and
# dlopen()s its compositor libraries, so it has no hard X11 dependency.
Recommends:     ca-certificates

%description
Tide is a segmented, resumable HTTP/HTTPS download manager split into a
daemon (tided), a scriptable CLI (tide) and a browser native-messaging host
(tide-host), plus an optional Wayland-native desktop UI (tide-gui).

The daemon is an ordinary user process: no root, no setuid, no capabilities.
It is started on demand by the CLI, the GUI or the browser extension, or at
login through the shipped systemd user unit.

%prep
%autosetup -p1 -n %{name}-%{version}

%build
# Cargo.lock is committed for applications; use it when present.
lock=""
[ -f Cargo.lock ] && lock="--locked"

export CARGO_TARGET_DIR=target
export CARGO_NET_RETRY=10

# tided, tide (from -p tide-cli), tide-host and the optional GUI.
cargo build --release $lock -p tided -p tide-cli -p tide-host -p tide-gui

%check
lock=""
[ -f Cargo.lock ] && lock="--locked"
CARGO_TARGET_DIR=target cargo test --release $lock -p tide-ipc -p tide-core

%install
install -d %{buildroot}%{_bindir}
install -d %{buildroot}%{_datadir}/applications
install -d %{buildroot}%{_datadir}/icons/hicolor/scalable/apps
install -d %{buildroot}%{_datadir}/mime/packages
install -d %{buildroot}%{_userunitdir}

for bin in tided tide tide-host; do
    install -m 0755 target/release/$bin %{buildroot}%{_bindir}/$bin
done
install -m 0755 target/release/tide-gui %{buildroot}%{_bindir}/tide-gui

install -m 0644 packaging/linux/tide.desktop \
    %{buildroot}%{_datadir}/applications/tide.desktop
install -m 0644 packaging/linux/tide.svg \
    %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/tide.svg
install -m 0644 packaging/linux/tide-mime.xml \
    %{buildroot}%{_datadir}/mime/packages/tide-mime.xml

# The unit is shipped verbatim except for ExecStart, which must point at the
# packaged binary rather than at %h/.local/bin/tided.
sed 's|^ExecStart=.*|ExecStart=%{_bindir}/tided|' \
    packaging/linux/tide.service > %{buildroot}%{_userunitdir}/tide.service
chmod 0644 %{buildroot}%{_userunitdir}/tide.service

%post
update-mime-database %{_datadir}/mime &>/dev/null || :
update-desktop-database %{_datadir}/applications &>/dev/null || :
echo "Tide installed. Enable the per-user daemon with:"
echo "  systemctl --user daemon-reload && systemctl --user enable --now tide.service"
echo "Then wire the browser extension:  tide-host install --browser all --extension-id <id>"

%postun
update-mime-database %{_datadir}/mime &>/dev/null || :
update-desktop-database %{_datadir}/applications &>/dev/null || :

%files
%doc docs/INSTALL.md docs/LINUX.md
%license LICENSE
%{_bindir}/tided
%{_bindir}/tide
%{_bindir}/tide-host
%{_bindir}/tide-gui
%{_datadir}/applications/tide.desktop
%{_datadir}/icons/hicolor/scalable/apps/tide.svg
%{_datadir}/mime/packages/tide-mime.xml
%{_userunitdir}/tide.service

%changelog
* Sat Dec 12 2026 Tide Maintainers <maintainers@tide.invalid> - 0.4.0-1
- Initial packaging: daemon, CLI, native-messaging host, optional GUI.
- Ship a systemd user unit, desktop entry, hicolor icon and MIME definition.
