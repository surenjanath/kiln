class Kiln < Formula
  desc "Ultra-fast local LLM server & AI Agent Studio with KV slot pinning and NVMe prefix cache"
  homepage "https://github.com/surenjanath/kiln"
  url "https://github.com/surenjanath/kiln/archive/refs/tags/v0.17.0.tar.gz"
  license "MIT"
  head "https://github.com/surenjanath/kiln.git", branch: "main"

  depends_on "rust" => :build
  depends_on "llama.cpp"

  def install
    system "cargo", "install", *std_cargo_args(path: "crates/kiln")
  end

  service do
    run [opt_bin/"kiln", "serve"]
    keep_alive true
    working_dir var
    log_path var/"log/kiln.log"
    error_log_path var/"log/kiln.log"
  end

  def caveats
    <<~EOS
      Start Kiln in the foreground:
        kiln serve

      Or run Kiln continuously as a background service:
        brew services start kiln

      Open Kiln Studio at:
        http://127.0.0.1:11435/
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/kiln --version")
  end
end
