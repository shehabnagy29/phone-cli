class PhoneCli < Formula
  desc "Unified zero-LLM-key CLI and MCP server for iPhone and Android"
  homepage "https://github.com/lusor-ai/phone-cli"
  version "0.7.5"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/lusor-ai/phone-cli/releases/download/v#{version}/phone-cli-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "88dc232472b843ca7c7b6a5529485b8ff8f6311faa9050d0a8a88883b07c95f0"
    else
      url "https://github.com/lusor-ai/phone-cli/releases/download/v#{version}/phone-cli-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "6701e7f666f4bbdc707cc93e3326ae4f5e02b5df6cfefa79244183e76d468d76"
    end
  end

  on_linux do
    depends_on arch: :x86_64
    url "https://github.com/lusor-ai/phone-cli/releases/download/v#{version}/phone-cli-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
    sha256 "2e02441c2f46b0d27d2851b3a4e8173ee2c47356e5f52d36d280c93b2d8fe8a6"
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
