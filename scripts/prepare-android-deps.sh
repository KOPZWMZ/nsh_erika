#!/usr/bin/env bash
#
# Android 构建前置：让 nsh 打包时带上 NDK 的 libc++_shared.so。
#
# 为什么要它：liberika 的 Android cdylib（libnsh.so）会带一条
#   DT_NEEDED  libc++_shared.so
# 而 libc++_shared.so 不是 Android 系统库，nsh 打包只把 lib/<abi>/libnsh.so 写进 APK，
# 于是 System.loadLibrary("nsh") 在动态链接阶段就失败、App 无日志秒退。
#
# 做法：把这颗 .so 包成一个 AAR。nsh 会把 AAR 里 jni/<abi>/*.so 原样解到 APK 的
# lib/<abi>/ 下（crates/nsh-cli/src/android.rs 的 native_for），由此满足那条 DT_NEEDED。
# AAR 里不放 classes.jar / res/，所以不会触发 d8 / aapt2，只贡献 .so。
#
# 用法：
#   ./scripts/prepare-android-deps.sh            # 生成 AAR（构建前跑一次；换 NDK 或加 ABI 后重跑）
#   ./scripts/prepare-android-deps.sh verify     # 检查已构建的产物：DT_NEEDED 是否有人兑付
#
# 环境变量：
#   ANDROID_NDK_HOME    NDK 根目录（缺省依次找 /opt/android-ndk、~/Android/Sdk/ndk/*）
#   NSH_ERIKA_APP       app 目录（缺省 = 所有带 nsh.json 的 examples/*/：四个 demo 都做）
#
# AAR 是**一份共享的**：`<repo>/.vendor/libcxx-shared.aar`；四个 demo 的 nsh.json 都指它
# （`"libraries": ["../../.vendor/libcxx-shared.aar"]`）。
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
AAR="$REPO/.vendor/libcxx-shared.aar"
# 下面两个由 verify 的循环按 app 赋值。
APP=""
# Rust target 里 app 的 cdylib 与 nsh 的 staging 目录（verify 用）。
STAGING=""

die() { echo "error: $*" >&2; exit 1; }
say() { echo "== $*"; }

find_ndk() {
    if [ -n "${ANDROID_NDK_HOME:-}" ]; then echo "$ANDROID_NDK_HOME"; return; fi
    if [ -d /opt/android-ndk ]; then echo /opt/android-ndk; return; fi
    local newest
    newest="$(ls -d "$HOME"/Android/Sdk/ndk/* 2>/dev/null | sort -V | tail -1 || true)"
    [ -n "$newest" ] && { echo "$newest"; return; }
    die "找不到 NDK：设 ANDROID_NDK_HOME，或装到 /opt/android-ndk、~/Android/Sdk/ndk/<version>"
}

NDK="$(find_ndk)"
PREBUILT="$(ls -d "$NDK"/toolchains/llvm/prebuilt/* 2>/dev/null | head -1 || true)"
[ -n "$PREBUILT" ] || die "$NDK 里没有 toolchains/llvm/prebuilt/<host>"
SYSROOT_LIB="$PREBUILT/sysroot/usr/lib"
TOOLCHAIN_BIN="$PREBUILT/bin"

# ABI（APK 的目录名）→ NDK sysroot 的 triple 目录名
ABIS="arm64-v8a:aarch64-linux-android armeabi-v7a:arm-linux-androideabi x86:i686-linux-android x86_64:x86_64-linux-android"

# erika 的 cargo git checkout 里没有 `third_party/dist/`（预编译依赖不进 git）。本地有
# liberika 工作副本的 dist 就把它拷进 checkout —— `erika/build.rs` 默认去
# `<checkout>/third_party/dist/<target>/lgpl/...` 找，这样 Android 构建不需要 ERIKA_*_DIR。
sync_erika_dist() {
    local cargo_home=${CARGO_HOME:-$HOME/.cargo}
    local rev rev_short checkout="" dir target dst
    local src=${NSH_ERIKA_DIST:-"$REPO/../liberika/third_party/dist"}
    rev=$(awk '/^name = "erika"$/ { seen = 1 } seen && /^source = "git\+/ {
        sub(/.*#/, ""); gsub(/"/, ""); print; exit }' "$REPO/Cargo.lock")
    rev_short=${rev:0:7}
    for dir in "$cargo_home"/git/checkouts/liberika-*/*; do
        if [ -d "$dir" ] && [ "$(basename "$dir")" = "$rev_short" ]; then
            checkout="$dir"
            break
        fi
    done
    if [ -z "$checkout" ]; then
        say "警告：找不到 erika 的 cargo checkout（$cargo_home/git/checkouts/liberika-*/$rev_short）；跳过 Android 原生依赖同步"
        return 0
    fi
    if [ ! -d "$src" ]; then
        say "警告：没找到 liberika 的原生依赖 dist（$src）"
        say "      Android 构建需要它；可在 liberika 里跑："
        say "      cargo run -p xtask -- deps build --profile lgpl --target aarch64-linux-android"
        say "      或设 NSH_ERIKA_DIST / ERIKA_*_DIR"
        return 0
    fi
    mkdir -p "$checkout/third_party/dist"
    for target in "$src"/*; do
        [ -d "$target" ] || continue
        dst="$checkout/third_party/dist/$(basename "$target")"
        if [ -e "$dst" ]; then
            continue
        fi
        cp -a "$target" "$dst"
        say "Android 原生依赖 $(basename "$target") → $dst"
    done
}

prepare() {
    say "NDK  $NDK"
    sync_erika_dist

    local pairs="" abi triple src
    for pair in $ABIS; do
        abi="${pair%%:*}"; triple="${pair#*:}"
        src="$SYSROOT_LIB/$triple/libc++_shared.so"
        if [ -f "$src" ]; then
            pairs="$pairs $abi=$src"
        elif [ "$abi" = "arm64-v8a" ]; then
            die "缺少 $src —— NDK 路径不对，或这是个残缺的 NDK"
        else
            echo "warning: 没有 $src，跳过 $abi" >&2
        fi
    done

    say "生成 $(realpath -m --relative-to="$REPO" "$AAR")"
    # 用 python3 的 zipfile 而不是 `zip`：Arch/CachyOS 默认不装 zip，unzip 却是有的。
    python3 - "$AAR" $pairs <<'PY'
import os, sys, zipfile

out, pairs = sys.argv[1], sys.argv[2:]
manifest = ('<manifest xmlns:android="http://schemas.android.com/apk/res/android" '
            'package="dev.liberika.libcxxshared"/>')
os.makedirs(os.path.dirname(out), exist_ok=True)

entries = [("AndroidManifest.xml", manifest)]
for pair in pairs:
    abi, src = pair.split("=", 1)
    if not os.path.isfile(src):
        sys.exit(f"missing {src}")
    entries.append((f"jni/{abi}/libc++_shared.so", src))

with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
    for name, payload in entries:
        if name in ("AndroidManifest.xml",):
            z.writestr(name, payload)
        else:
            z.write(payload, name)

with zipfile.ZipFile(out) as z:
    for info in z.infolist():
        print(f"  {info.file_size:>9} {info.filename}")
PY

    say "检查 nsh.json"
    local app nsh_json
    while IFS= read -r app; do
        nsh_json="$app/nsh.json"
        [ -f "$nsh_json" ] || die "没有 $nsh_json"
        if grep -q 'libcxx-shared\.aar' "$nsh_json"; then
            echo "  ${app#"$REPO"/}: 已声明 $(grep -o '[^"]*libcxx-shared\.aar' "$nsh_json" | head -1)"
        else
            cat >&2 <<'EOF'
  还没声明。在 nsh.json 的顶层加：

      "android": { "libraries": ["../../.vendor/libcxx-shared.aar"] }

EOF
            exit 1
        fi
    done < <(apps)
    say "好了。换 NDK、或给 app 加 ABI 之后，重跑这个脚本。"
}

verify_one() {
    if [ ! -d "$STAGING" ]; then
        echo "  还没构建过 Android 包（$STAGING），跳过"
        return 0
    fi
    [ -x "$TOOLCHAIN_BIN/llvm-readelf" ] || die "NDK 里没有 llvm-readelf：$TOOLCHAIN_BIN"

    local apk=""
    for candidate in "$APP"/.nsh/rust/android/*.apk "$APP"/.nsh/out/*.apk; do
        [ -f "$candidate" ] && { apk="$candidate"; break; }
    done

    local abi_dir abi so rc=0 needed name
    for abi_dir in "$STAGING"/*/; do
        [ -f "$abi_dir/libnsh.so" ] || continue
        abi="$(basename "$abi_dir")"
        so="$abi_dir/libnsh.so"
        say "$abi"

        # 1) 这条 .so 借了哪些非系统库
        local missing_libs=""
        for name in $("$TOOLCHAIN_BIN/llvm-readelf" -d "$so" | sed -n 's/.*NEEDED.*\[\(.*\)\]/\1/p'); do
            case "$name" in
                libc.so|libm.so|libdl.so|liblog.so|libandroid.so|libaaudio.so|\
                libmediandk.so|libcamera2ndk.so|libjnigraphics.so|libEGL.so|libGLESv2.so|\
                libvulkan.so|libnativewindow.so|libOpenSLES.so|libz.so|libstdc++.so)
                    ;;
                *) missing_libs="$missing_libs $name" ;;
            esac
        done

        if [ -z "$missing_libs" ]; then
            echo "  DT_NEEDED: 只依赖系统库"
            continue
        fi
        echo "  DT_NEEDED（需自带）:$missing_libs"

        # 2) 未解析的 C++ 符号：说明静态链没链全，仍会缺运行时
        local unresolved
        unresolved="$("$TOOLCHAIN_BIN/llvm-nm" -u "$so" 2>/dev/null | grep -cE '__ndk1|__cxa|_Unwind' || true)"
        [ "$unresolved" = "0" ] || { echo "  未解析 C++ 符号 $unresolved 个"; rc=1; }

        # 3) APK 里有没有人兑付
        if [ -z "$apk" ]; then
            echo "  还没打包，跳过分发检查"
            continue
        fi
        for name in $missing_libs; do
            if unzip -l "$apk" | grep -q "lib/$abi/$name"; then
                echo "  APK: lib/$abi/$name 有"
            else
                echo "  APK: lib/$abi/$name 缺失 —— 跑 prepare 生成 AAR，并确认 nsh.json 已声明"
                rc=1
            fi
        done
    done

    [ -n "$apk" ] && say "APK $(realpath --relative-to="$REPO" "$apk")"
    return $rc
}

# 四个 demo 的 app 目录（带 nsh.json 的 examples/*/）。
apps() {
    if [ -n "${NSH_ERIKA_APP:-}" ]; then
        printf '%s\n' "$NSH_ERIKA_APP"
    else
        local dir
        for dir in "$REPO"/examples/*/; do
            [ -f "${dir}nsh.json" ] && printf '%s\n' "${dir%/}"
        done
    fi
}

verify() {
    local app rc=0 any=0
    while IFS= read -r app; do
        any=1
        APP="$app"
        STAGING="$APP/.nsh/rust/android-rust-release/lib"
        say "app: ${APP#"$REPO"/}"
        verify_one || rc=1
    done < <(apps)
    [ "$any" = 1 ] || die "找不到 app（examples/*/nsh.json）"
    return $rc
}

case "${1:-prepare}" in
    prepare) prepare ;;
    verify) verify ;;
    *) die "用法: $0 [prepare|verify]" ;;
esac
