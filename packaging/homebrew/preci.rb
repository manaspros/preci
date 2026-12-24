# Template. The release fills the {{...}} fields (packaging/scripts/render.mjs)
# and copies the result to Formula/preci.rb in the tap.
class Preci < Formula
  desc "Local CI for coding agents"
  homepage "https://github.com/{{REPO}}"
  version "{{VERSION}}"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/{{REPO}}/releases/download/v{{VERSION}}/preci-aarch64-apple-darwin.tar.gz"
      sha256 "{{SHA256:aarch64-apple-darwin}}"
    end
    on_intel do
      url "https://github.com/{{REPO}}/releases/download/v{{VERSION}}/preci-x86_64-apple-darwin.tar.gz"
      sha256 "{{SHA256:x86_64-apple-darwin}}"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/{{REPO}}/releases/download/v{{VERSION}}/preci-aarch64-unknown-linux-musl.tar.gz"
      sha256 "{{SHA256:aarch64-unknown-linux-musl}}"
    end
    on_intel do
      url "https://github.com/{{REPO}}/releases/download/v{{VERSION}}/preci-x86_64-unknown-linux-musl.tar.gz"
      sha256 "{{SHA256:x86_64-unknown-linux-musl}}"
    end
  end

  def install
    bin.install "preci"
  end

  test do
    assert_match "preci #{version}", shell_output("#{bin}/preci --version")
  end
end
