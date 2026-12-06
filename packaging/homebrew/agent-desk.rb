class AgentDesk < Formula
  desc "Native Rust TUI cockpit and CLI for parallel tmux coding agents"
  homepage "https://github.com/KarimMesallam/agent-desk"
  version "0.1.1"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-apple-darwin.tar.gz"
      sha256 "97828b83d4d2c904e091393e7b77c0d6697364706b3518924fed220f320c5486"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-apple-darwin.tar.gz"
      sha256 "b72c524e123a216e9a3a9d2bef622ccb49d6a2a5297273ccb5a12ec352406249"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "a3b46dc333577afd62e8828f67f8c1953a424e92f7a81a00cc258d480d2450ff"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "23e4e6a747550275cdcae336d0c1f553fac92f7a02da89afb05c500dee947f3e"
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
