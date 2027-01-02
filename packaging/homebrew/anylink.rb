# Homebrew formula for AnyLink (native Rust CLI & daemon).
# SHA-256 checksums verified from v2.0.1 SHA256SUMS.txt.
class Anylink < Formula
  desc "Zero-latency cross-platform isolated Docker sandbox, mesh orchestrator, and workspace linker"
  homepage "https://github.com/fauzulkc/AnyLink"
  version "2.0.1"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/fauzulkc/AnyLink/releases/download/v#{version}/anylink-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "be5e2ee74a1d50d95f96dc6a30bc3e7452a33e9a3afa19b11e4be11c2996a9ae"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/fauzulkc/AnyLink/releases/download/v#{version}/anylink-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "04edec3f5e30b546209f5c1e7f3527ec3ab3fa30b5d5e10af75dd279e72c4b33"
    else
      url "https://github.com/fauzulkc/AnyLink/releases/download/v#{version}/anylink-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "49d6f29b7b20559c9dceca78d70a7739a647d142c2a1ddeb7124a0aac1129d1d"
    end
  end

  def install
    bin.install "anylink"
  end

  test do
    assert_match "anylink", shell_output("#{bin}/anylink --version")
  end
end
