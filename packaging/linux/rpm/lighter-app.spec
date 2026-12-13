# Lighter's .rpm (docs/DISTRIBUTION.md §4.3.3). `cargo xtask package-linux --format rpm` stages
# every file at its installed path and mode (the layout of §4.3.1), fills the placeholders in
# this template, and runs `rpmbuild -bb --target <arch>` on the result in the manylinux_2_28
# (AlmaLinux 8, rpm 4.14) container, so every supported distribution reads the package.
# It is not signed (§2.4): dnf installs local packages without a signature, zypper with
# --allow-unsigned-rpm, rpm with --nosignature.

# The binaries are release builds, already stripped: no debuginfo package, no build-id links and
# none of the brp scripts that would rewrite them.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none
# The bundled programs and the Nautilus extension are private: they provide nothing to other
# packages. Requires stay automatic: glibc and libgcc only, which the ELF audit makes sure of.
%global __provides_exclude_from ^%{_prefix}/lib/lighter/.*$
# Reproducible: build time and file times from SOURCE_DATE_EPOCH, a fixed build host name.
%global use_source_date_epoch_as_buildtime 1
%global clamp_mtime_to_source_date_epoch 1
%global _buildhost lighter-build
%global _binary_payload w9.zstdio
# lighter-app-<version>-1.<arch>.rpm, without the per-architecture folder.
%global _rpmfilename %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm

Name:           lighter-app
Version:        @VERSION@
Release:        1
Summary:        Make files smaller without visible loss
Packager:       @MAINTAINER@
Group:          Applications/Multimedia
License:        (MIT OR Apache-2.0) AND GPL-3.0-or-later
URL:            @HOMEPAGE@
BugURL:         @BUGS@
# Debian, Ubuntu and others ship an unrelated `lighter` that also installs /usr/bin/lighter.
Conflicts:      lighter
# lighter-app loads these with dlopen when it opens a window; the command line tool and
# `lighter serve` need none of them. Named by soname, so every rpm distribution resolves them.
Recommends:     libvulkan.so.1()(64bit)
Recommends:     libEGL.so.1()(64bit)
Recommends:     libGL.so.1()(64bit)
Recommends:     libwayland-client.so.0()(64bit)
Recommends:     libxkbcommon.so.0()(64bit)
Recommends:     libxkbcommon-x11.so.0()(64bit)
Recommends:     libX11.so.6()(64bit)
Recommends:     libXcursor.so.1()(64bit)
Recommends:     libXrandr.so.2()(64bit)
Recommends:     libXi.so.6()(64bit)
Recommends:     fontconfig
Recommends:     mesa-vulkan-drivers
Recommends:     mesa-dri-drivers

%description
Lighter shrinks images, videos, documents, audio and archives on this
computer, offline. Drop files on its window, run lighter in a terminal, or
right-click them in a file manager and choose Make Lighter.

The package holds the command line tool, the desktop app, the isolated
conversion workers with the FFmpeg and qpdf builds they use, Make Lighter for
GNOME Files, Dolphin, Nemo, PCManFM-Qt and elementary Files (Thunar users get
it at their next login), and a lighter-serve systemd unit for the web
interface, installed disabled.

%install
cp -a '@ROOT@'/. %{buildroot}/

%files -f @FILES@

%changelog
* @DATE@ @MAINTAINER@ - @VERSION@-1
- Lighter @DISPLAY_VERSION@. Release notes: @HOMEPAGE@/releases/tag/@TAG@
