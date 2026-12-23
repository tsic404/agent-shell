{
  description = "Agent Shell — Linux desktop agent shell";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils, ... }:
    let
      # C-163 的 Nix 系统集成：规则经 services.udev.packages 交付（编号 60 早于
      # 73-seat-late.rules，uaccess 才会被消费；services.udev.extraRules 会落到
      # 99-local.rules，不能使用），boot.kernelModules 在启动时加载 uinput。
      # 模块同时交付 CLI 与用户服务；激活脚本在 udevd 之后重载/触发规则并核对
      # 活动本地 seat UID 的有效访问权限，失败使激活非零。
      agentShellModule = { lib, pkgs, ... }:
        let
          pkg = self.packages.${pkgs.stdenv.hostPlatform.system}.agent-shell;
          activate = pkgs.writeShellScript "agent-shell-uinput-activate"
            (builtins.readFile ./agent-shell-uinput-activate.sh);
        in
        {
          boot.kernelModules = [ "uinput" ];
          services.udev.packages = [ pkg ];
          environment.systemPackages = [ pkg ];
          systemd.packages = [ pkg ];
          systemd.user.services.agent-shell-daemon.wantedBy = [ "graphical-session.target" ];
          # 新规则由 etc 激活脚本落盘，udevd 阶段先执行；两者之后才重载/触发/验权。
          system.activationScripts.agent-shell-uinput = lib.stringAfter [ "udevd" "etc" ] ''
            export PATH=${lib.makeBinPath [ pkgs.kmod pkgs.systemd pkgs.util-linux pkgs.coreutils pkgs.bash ]}:''${PATH:-}
            ${activate} || exit 1
          '';
        };
    in
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        rustPlatform = pkgs.rustPlatform;

        # §20.6 打包依赖清单：系统依赖
        buildInputs = with pkgs; [
          # pipewire 可选：仅 portal-screencast feature（默认）需要；
          # 无 dev 头发行版用 --no-default-features 构建即可省略。
          pipewire
          systemdMinimal
          pkg-config
          # extension.js 语法校验（doCheck 用 node 纯解析；gjs 无 --check-syntax）
          nodejs
        ];

        # agent-shell workspace 根
        workspaceRoot = ./../..;

        # 默认走 BE：--no-default-features（portal-screencast 关闭，capture 走
        # Screenshot/X11 降级链）。nixpkgs 自带 pipewire 头满足门槛（>= 0.3.37）
        # 时启用 portal-screencast；旧 nixpkgs 固定版本保持 BE。
        cargoFeaturesFlags = if pkgs.lib.versionAtLeast pkgs.pipewire.version "0.3.37" then "" else "--no-default-features";

        # §20.2 打包：agent-shell（daemon + cli + mcp）
        agent-shell = rustPlatform.buildRustPackage {
          pname = "agent-shell";
          version = "0.1.0";
          src = workspaceRoot;

          cargoLock = {
            lockFile = "${workspaceRoot}/Cargo.lock";
          };

          inherit buildInputs;

          # 无 .git 的 Nix 沙箱构建也要把来源修订写进二进制（§20.7）。
          env = {
            AGENT_SHELL_GIT_COMMIT = self.shortRev or self.dirtyShortRev or "unknown";
          };

          # D2 编译策略：release profile lto + strip
          # （Cargo.toml [profile.release] 已定义，cargo build --release 自动应用）

          # 只构建 daemon + cli + mcp 二进制
          buildPhase = ''
            runHook preBuild
            cargo build --release -p agent-shell-daemon -p agent-shell-cli -p mcp ${cargoFeaturesFlags}
            runHook postBuild
          '';

          # 安装 systemd user service + udev rules + 二进制
          postInstall = ''
            # systemd user service（§22.2 D1）
            # nix 部署二进制位于 $out/bin，ExecStart 需替换 deb/arch 的 /usr/bin 路径
            substituteInPlace daemon/agent-shell-daemon.service \
              --replace-fail '/usr/bin/agent-shell-daemon' "$out/bin/agent-shell-daemon"
            install -Dm644 daemon/agent-shell-daemon.service \
              $out/lib/systemd/user/agent-shell-daemon.service
            # KWin 私有 Wayland 接口授权（§7.6：desktop 的 Exec 须指向实际 daemon 二进制）
            substituteInPlace daemon/org.agentshell.Daemon.desktop \
              --replace-fail '/usr/bin/agent-shell-daemon' "$out/bin/agent-shell-daemon"
            install -Dm644 daemon/org.agentshell.Daemon.desktop \
              $out/share/applications/org.agentshell.Daemon.desktop
            # udev rules for /dev/uinput（C-163：uaccess + logind 会话 ACL，不建组；
            # 编号 60 早于 73-seat-late.rules，由 services.udev.packages 交付）
            install -Dm644 packaging/debian/60-agent-shell-uinput.rules \
              $out/lib/udev/rules.d/60-agent-shell-uinput.rules
            # GNOME Shell Extension（§8.1 系统级部署；用户级启用走 `agent-shell extension enable`）
            install -Dm644 components/compositor/mutter/src/extension.js \
              $out/share/gnome-shell/extensions/agent-shell-bridge@tsic.top/extension.js
            install -Dm644 components/compositor/mutter/src/metadata.json \
              $out/share/gnome-shell/extensions/agent-shell-bridge@tsic.top/metadata.json
          '';

          doCheck = true;

          meta = with pkgs.lib; {
            description = "Agent Shell — Linux desktop agent shell (daemon + CLI + MCP)";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        };

        # §20.2 打包：agent-shell-rootd（特权代理，独立可装）
        agent-shell-rootd = rustPlatform.buildRustPackage {
          pname = "agent-shell-rootd";
          version = "0.1.0";
          src = workspaceRoot;

          cargoLock = {
            lockFile = "${workspaceRoot}/Cargo.lock";
          };

          buildInputs = with pkgs; [
            systemdMinimal
            pkg-config
          ];

          env = {
            AGENT_SHELL_GIT_COMMIT = self.shortRev or self.dirtyShortRev or "unknown";
          };

          buildPhase = ''
            runHook preBuild
            cargo build --release -p agent-shell-rootd
            runHook postBuild
          '';

          # rootd 二进制 + polkit policy + pkexec + systemd system unit
          postInstall = ''
            # polkit policy（§23.4.2）
            install -Dm644 packaging/com.agentshell.policy \
              $out/share/polkit-1/actions/com.agentshell.policy
            # pkexec 兜底入口（§23.4.1 通道 3）
            install -Dm755 packaging/rootd-pkexec \
              $out/lib/agent-shell/rootd-pkexec
            # D-Bus system policy（允许 rootd 注册 org.agentshell.Rootd）
            install -Dm644 packaging/org.agentshell.Rootd.conf \
              $out/share/dbus-1/system.d/org.agentshell.Rootd.conf
            install -Dm644 rootd/agent-shell-rootd.service \
              $out/lib/systemd/system/agent-shell-rootd.service
          '';

          doCheck = true;

          meta = with pkgs.lib; {
            description = "Agent Shell rootd — privileged proxy (systemd system unit, polkit whitelist)";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        };
      in
      {
        packages = {
          inherit agent-shell agent-shell-rootd;
          default = agent-shell;
        };

        devShells.default = pkgs.mkShell {
          inherit buildInputs;
        };
      })
    // {
      nixosModules.default = agentShellModule;
      nixosModules.agent-shell = agentShellModule;
    };
}
