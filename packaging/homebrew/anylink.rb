# Homebrew formula for AnyLink (native Rust CLI & daemon).
# SHA-256 checksums verified from v2.0.0 SHA256SUMS.txt.
class Anylink < Formula
  desc "Zero-latency cross-platform isolated Docker sandbox, mesh orchestrator, and workspace linker"
  homepage "https://github.com/fauzulkc/AnyLink"
  version "2.0.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/fauzulkc/AnyLink/releases/download/v#{version}/anylink-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "ab296279d260cd65844c15ad0e473e873d2245917f1debed79bc3c13c453b883"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/fauzulkc/AnyLink/releases/download/v#{version}/anylink-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "3375d1022223c76fea63a828af2cb5619b3340054b0e9bea7a2f8d6312beb711"
    else
      url "https://github.com/fauzulkc/AnyLink/releases/download/v#{version}/anylink-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "6ec28376ceb9309cf28de46a06d07fdd2d412e7eb90fed348db357569f760b56"
    end
  end

  def install
    bin.install "anylink"
  end

  test do
    assert_match "anylink", shell_output("#{bin}/anylink --version")
  end
end
