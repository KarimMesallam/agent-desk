class AgentDesk < Formula
  desc "Native Rust TUI cockpit and CLI for parallel tmux coding agents"
  homepage "https://github.com/KarimMesallam/agent-desk"
  version "0.1.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-apple-darwin.tar.gz"
      sha256 "b16788f819e1d78f51576b92e7fc38773256b8d634653c6f4811cf08103862c2"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-apple-darwin.tar.gz"
      sha256 "b97a97c384f6a5c53913595dca8356052ceda7f6549e96947cbd5a3b18c20bd1"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "d3eebd942ce6fa71fdf5f43925ff965299fdd8fee28ab6d7e9a0ee015141756a"
    else
      url "https://github.com/KarimMesallam/agent-desk/releases/download/v#{version}/agent-desk-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "eb1a3f81242dafba5b3a7fd6955c11e096f7c599127f78f7f50bd581483019f8"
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
