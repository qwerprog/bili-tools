class Bit < Formula
  desc "B站终端多功能工具箱 (Bilibili CLI toolbox)"
  homepage "https://github.com/qwerprog/bili-tools"
  version "1.0.4"
  license "MIT"

  on_intel do
    url "https://github.com/qwerprog/bili-tools/releases/download/v1.0.4/bit-v1.0.4-darwin-amd64.zip"
    sha256 "9345451a12fe0bb96d0cbf1a297400c4e1585f76266cd53efea7b357b37c3c53"
  end

  on_arm do
    url "https://github.com/qwerprog/bili-tools/releases/download/v1.0.4/bit-v1.0.4-darwin-arm64.zip"
    sha256 "5db454e1b5ad6f5eef608ac41aec99b81c6397b881f510c2c7b57b38dfdd29a0"
  end

  def install
    bin.install "bit"
  end

  test do
    assert_match "1.0.4", shell_output("#{bin}/bit --version")
  end
end
