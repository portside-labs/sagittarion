#!/usr/bin/env bash
# Packages a release build for Linux as a .tar.gz and a Debian package (.deb):
#
#   packaging/linux/package.sh <target triple> <version> <output folder>
#   e.g. packaging/linux/package.sh x86_64-unknown-linux-gnu 1.0.0 dist
#
# Expects target/<target triple>/release/sagittarion to be built. Needs dpkg-deb and dpkg-shlibdeps
# (Debian/Ubuntu's dpkg-dev).
set -euo pipefail

target=$1
version=$2
out=$3

root=$(cd "$(dirname "$0")/../.." && pwd)
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
bin="$root/target/$target/release/sagittarion"
id=io.portsidelabs.sagittarion

case "$target" in
  x86_64-*) arch=x64; deb_arch=amd64 ;;
  aarch64-*) arch=arm64; deb_arch=arm64 ;;
  *) echo "unknown target $target" >&2; exit 1 ;;
esac

desktop() {
  cat <<EOF
[Desktop Entry]
Type=Application
Name=Sagittarion
GenericName=Database browser
Comment=A fast SQL editor and database browser
Exec=$1
Icon=$id
Terminal=false
Categories=Development;Database;
Keywords=SQL;database;PostgreSQL;MySQL;SQLite;MongoDB;Redis;
StartupWMClass=$id
EOF
}

# The archive: the program, its icon and a desktop entry to copy into ~/.local/share.
name="sagittarion-$version-linux-$arch"
dir="$work/$name"
mkdir -p "$dir"
install -m 755 "$bin" "$dir/sagittarion"
install -m 644 "$root/app/assets/icon.png" "$dir/$id.png"
desktop sagittarion > "$dir/$id.desktop"
install -m 644 "$root/LICENSE" "$dir/LICENSE"
tar -C "$work" -czf "$out/$name.tar.gz" "$name"

# The Debian package.
pkg="$work/deb"
install -Dm 755 "$bin" "$pkg/usr/bin/sagittarion"
install -Dm 644 "$root/app/assets/icon.png" "$pkg/usr/share/icons/hicolor/512x512/apps/$id.png"
mkdir -p "$pkg/usr/share/applications"
desktop /usr/bin/sagittarion > "$pkg/usr/share/applications/$id.desktop"
install -Dm 644 "$root/LICENSE" "$pkg/usr/share/doc/sagittarion/copyright"

# Libraries the program links to, as package names (dpkg-shlibdeps wants a debian/control to exist).
# The windowing and OpenGL libraries are opened at run time, so they are listed by hand.
mkdir -p "$work/shlibs/debian"
echo "Source: sagittarion" > "$work/shlibs/debian/control"
linked=$(cd "$work/shlibs" && dpkg-shlibdeps -O -e "$pkg/usr/bin/sagittarion" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
depends="${linked:+$linked, }libxkbcommon0, libgl1, libx11-6 | libwayland-client0"

mkdir -p "$pkg/DEBIAN"
cat > "$pkg/DEBIAN/control" <<EOF
Package: sagittarion
Version: $version
Section: devel
Priority: optional
Architecture: $deb_arch
Maintainer: Portside Labs LLC <hello@portsidelabs.io>
Homepage: https://portsidelabs.io/sagittarion
Depends: $depends
Recommends: xdg-desktop-portal, gnome-keyring | kwalletmanager
Suggests: unixodbc
Description: Fast SQL editor and database browser
 Sagittarion is a native database GUI for PostgreSQL, CockroachDB, MySQL,
 MariaDB, SQLite, SQL Server, MongoDB, Redis, DuckDB, ClickHouse, Turso,
 Snowflake and ODBC data sources, built to query and scroll through millions
 of rows.
EOF
dpkg-deb --build --root-owner-group "$pkg" "$out/sagittarion_${version}_${deb_arch}.deb" >/dev/null
echo "Built $out/$name.tar.gz and $out/sagittarion_${version}_${deb_arch}.deb"
