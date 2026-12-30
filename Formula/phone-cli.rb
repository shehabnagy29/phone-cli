class PhoneCli < Formula
  desc "Unified zero-LLM-key CLI and MCP server for iPhone and Android"
  homepage "https://github.com/lusor-ai/phone-cli"
  version "0.7.2"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/lusor-ai/phone-cli/releases/download/v#{version}/phone-cli-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "ac4d1ff40c9b9d76d900adba3273f66219660736b52f7eccd1cdb2b0c43788fd"
    else
      url "https://github.com/lusor-ai/phone-cli/releases/download/v#{version}/phone-cli-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "1a1c9e0039f48d95f4751d0189d5336672c8d5beb21b932f4ea1aa7456ba49c4"
    end
  end

  on_linux do
    depends_on arch: :x86_64
    url "https://github.com/lusor-ai/phone-cli/releases/download/v#{version}/phone-cli-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
    sha256 "2b302b6828e4e9f14e1287a1f482d42e6a8e7ebff25b5c45d51eb006faa69f2d"
  end

  def install
    bin.install "phone"
    bin.install_symlink "phone" => "phone-cli"
    (bin/"android-engine").install "android-engine/classes.dex" if File.file?("android-engine/classes.dex")
  end

  test do
    assert_match "phone-cli #{version}", shell_output("#{bin}/phone --version")
  end
end
