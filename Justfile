# TMOP 开发常用命令

# 默认目标：构建 debug 版本
default: build

build:
	cargo build

run:
	cargo run

release:
	cargo build --release

test:
	cargo test

lint:
	cargo clippy --all-targets -- -D warnings

# 只推进 Cargo.toml 的 patch 版本号；deploy-workshop 在构建前调用
bump-version:
	py tools/deploy_workshop.py --bump-only

# 构建 Windows x64 release 并部署到 C:\workshop\tmop-<版本>\TMOP-windows-x64.exe
deploy-workshop: bump-version
	cargo build --release
	py tools/deploy_workshop.py --no-bump --no-build
