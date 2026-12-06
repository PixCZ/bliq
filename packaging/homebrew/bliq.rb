# Source of the Homebrew formula in PixCZ/homebrew-tap. `.github/workflows/release.yml` drops this
# comment, fills in `url` and `sha256` for the released tag, adds the `bottle do` block for the
# Apple Silicon bottle, and pushes the result to the tap.
class Bliq < Formula
  desc "Lightweight Metal-accelerated Quake-style drop-down terminal for macOS"
  homepage "https://github.com/PixCZ/bliq"
  url "https://github.com/PixCZ/bliq/archive/refs/tags/v0.1.0.tar.gz"
  sha256 "REPLACE_WITH_RELEASE_TARBALL_SHA256"
  license "GPL-3.0-or-later"
  head "https://github.com/PixCZ/bliq.git", branch: "main"

  depends_on :macos
  depends_on "rust" => :build

  def install
    system "cargo", "build", "--release", "--locked"
    system "scripts/bundle-app.sh",
           "--binary", "target/release/bliq",
           "--out", prefix/"bliq.app",
           "--version", version.to_s
    bin.install_symlink prefix/"bliq.app/Contents/MacOS/bliq"
  end

  service do
    run [opt_prefix/"bliq.app/Contents/MacOS/bliq", "--hidden"]
    keep_alive successful_exit: false
    process_type :interactive
  end

  def caveats
    <<~EOS
      To add bliq to /Applications and Spotlight (bliq repoints the alias after `brew upgrade`):
        osascript -e 'tell application "Finder" to make alias file to POSIX file "#{opt_prefix}/bliq.app" at POSIX file "/Applications"'

      To start bliq hidden in the background automatically at login:
        brew services start bliq

      For password-field / Secure Input support, open Settings (Cmd+,) -> Hotkey
      to install the macOS Quick Action (uses #{HOMEBREW_PREFIX}/bin/bliq).
    EOS
  end

  test do
    assert_match "bliq #{version}", shell_output("#{bin}/bliq --version")
    assert_predicate prefix/"bliq.app/Contents/Info.plist", :exist?
    assert_predicate prefix/"bliq.app/Contents/Resources/AppIcon.icns", :exist?
  end
end
