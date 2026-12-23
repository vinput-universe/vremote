Name:           vremote
Version:        @VREMOTE_VERSION@
Release:        1%{?dist}
Summary:        Multi-device Linux voice remote daemon, PipeWire virtual mic, CLI, and native visual configurator

License:        GPL-3.0-or-later
URL:            https://github.com/vinput-universe/vremote
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  rust >= 1.95
BuildRequires:  clang-devel
BuildRequires:  dbus-devel
BuildRequires:  fontconfig-devel
BuildRequires:  freetype-devel
BuildRequires:  libxcb-devel
BuildRequires:  libxkbcommon-devel
BuildRequires:  libxkbcommon-x11-devel
BuildRequires:  pipewire-devel
BuildRequires:  pkgconfig
BuildRequires:  wayland-devel

Requires:       bluez
Requires:       dbus
Requires:       pipewire
Requires:       freetype
Requires:       libxkbcommon-x11

%description
vremote is a general-purpose Linux daemon, persistent PipeWire virtual
microphone, CLI, and native visual configurator for Bluetooth (ATVV)
and USB voice remotes.

%prep
%autosetup -n %{name}-%{version}

%build
cargo build --release --workspace

%install
install -Dm755 target/release/vremote %{buildroot}%{_bindir}/vremote
install -Dm755 target/release/vremote-daemon %{buildroot}%{_bindir}/vremote-daemon
install -Dm755 target/release/vremote-gui %{buildroot}%{_bindir}/vremote-gui
install -Dm644 data/vremote-daemon.service %{buildroot}%{_userunitdir}/vremote-daemon.service
install -Dm644 data/vremote-gui.desktop %{buildroot}%{_datadir}/applications/vremote-gui.desktop
cp -R data/icons %{buildroot}%{_datadir}/

%files
%doc README.md README_zh.md
%{_bindir}/vremote
%{_bindir}/vremote-daemon
%{_bindir}/vremote-gui
%{_userunitdir}/vremote-daemon.service
%{_datadir}/applications/vremote-gui.desktop
%{_datadir}/icons/hicolor/*/apps/vremote-gui.png
%{_datadir}/icons/hicolor/scalable/apps/vremote-gui.svg

%changelog
* Thu Dec 17 2026 xifan233 <xifan2333@gmail.com> - @VREMOTE_VERSION@-1
- Initial vremote release
