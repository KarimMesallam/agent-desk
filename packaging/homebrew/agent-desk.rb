class AgentDesk < Formula
  desc "Vendor-neutral Rust TUI cockpit and CLI for cloud and local tmux coding agents"
  homepage "https://agent-desk.sh"
  version "0.2.1"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-apple-darwin.tar.gz"
      sha256 "67490ee8a5b014efe6e1993bc6d412dcfb238ae884b442e7c8d5c66f898f2d4d"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-apple-darwin.tar.gz"
      sha256 "b56909824238e0ff1700ced445578960991bd72e555181b8c898ac153650f3d1"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "a99d44cde29e08633483175d52f4a3b5616c296784681d58f8c0500c392d0eec"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "8434a75cdb8fd5f5df98388fad4c5318e646d89dcddae6d794cd6ac60c56a5b4"
    end
  end

  depends_on "python@3.12"
  depends_on "tmux"

  def install
    libexec.install "bin", "tmux", "skills"
    libexec.install "VERSION" if File.exist?("VERSION")
    %w[desk desk-ui desk-mcp desk-stop desk-ask desk-agy-hook].each do |cmd|
      bin.install_symlink libexec/"bin"/cmd
    end
  end

  def caveats
    <<~EOS
      Run `desk init --project myapp ~/path/to/myapp` to register your first project,
      wire Antigravity (agy) question hooks, and optionally install the bundled agent skill.
      Before `brew uninstall agent-desk`, run `desk uninstall --keep-bins` to cleanly
      remove only the hooks and skill entries Desk added.
    EOS
  end

  test do
    assert_match "usage: desk", shell_output("#{bin}/desk --help")
  end
end
