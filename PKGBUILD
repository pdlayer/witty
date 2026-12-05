# Maintainer: pdlayer
#
# Local source build: run `makepkg -si` from the project root.
# This PKGBUILD builds the working tree in $startdir, so it is meant for
# development and local installation. For an AUR release package, replace
# `source=()` with the release tarball and its checksum.

pkgname=witty
pkgver=0.1.2
pkgrel=1
pkgdesc="A GPU-rendered terminal emulator for Linux"
arch=('x86_64' 'aarch64')
url="https://github.com/pdlayer/witty"
license=('MPL-2.0')
depends=(
  'fontconfig'
  'gcc-libs'
)
makedepends=(
  'rust'
  'shaderc'
)
optdepends=(
  'vulkan-icd-loader: Vulkan loader for the GPU renderer'
  'vulkan-driver: Vulkan driver for the GPU renderer (mesa, nvidia-utils, ...)'
)
options=('!debug')
source=()
sha256sums=()

build() {
  cd "$startdir"
  cargo build --release --locked
}

package() {
  cd "$startdir"

  install -Dm755 target/release/witty "$pkgdir/usr/bin/witty"
  install -Dm644 witty.desktop "$pkgdir/usr/share/applications/witty.desktop"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
}
