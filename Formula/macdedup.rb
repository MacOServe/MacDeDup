class Macdedup < Formula
  desc "Reclaim disk space on macOS using APFS space-saving clones"
  homepage "https://github.com/nateProjects/MacDeDup"
  url "https://github.com/nateProjects/MacDeDup/releases/download/v1.2.0/MacDeDup-v1.2.0-macos-universal.tar.gz"
  sha256 "9597e47bf8a85e0c45251365eb305bbb49b35c185151830b984a5dd7e64f5cf3"

  depends_on :macos

  def install
    bin.install "MacDeDup"
  end

  test do
    assert_match "APFS", shell_output("#{bin}/MacDeDup --help 2>&1")
  end
end
