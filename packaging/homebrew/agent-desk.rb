class AgentDesk < Formula
  desc "Native Rust TUI cockpit and CLI for parallel tmux coding agents"
  homepage "https://github.com/KarimMesallam/agent-desk"
  version "0.1.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_MACOS_ARM64_SHA256"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_MACOS_X86_64_SHA256"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_LINUX_ARM64_SHA256"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_LINUX_X86_64_SHA256"
    end
  end

  depends_on "python@3.12"
  depends_on "tmux"

  def install
    libexec.install "bin", "tmux", "skills"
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
