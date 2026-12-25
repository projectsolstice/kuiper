# shellcheck shell=sh
# Source this file to make the active kuiper profile visible to your shell.
KUIPER_CURRENT=${KUIPER_DATA_DIR:-${XDG_DATA_HOME:+$XDG_DATA_HOME/kuiper}}
KUIPER_CURRENT=${KUIPER_CURRENT:-$HOME/.local/share/kuiper}/current

case ":${PATH:-}:" in
*":$KUIPER_CURRENT/bin:"*) ;;
*) PATH="${PATH:+$PATH:}$KUIPER_CURRENT/bin" ;;
esac
case ":${PKG_CONFIG_PATH:-}:" in
*":$KUIPER_CURRENT/lib/pkgconfig:"*) ;;
*) PKG_CONFIG_PATH="$KUIPER_CURRENT/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}" ;;
esac
case ":${CPATH:-}:" in
*":$KUIPER_CURRENT/include:"*) ;;
*) CPATH="$KUIPER_CURRENT/include${CPATH:+:$CPATH}" ;;
esac
case ":${LD_RUN_PATH:-}:" in
*":$KUIPER_CURRENT/lib:"*) ;;
*) LD_RUN_PATH="${LD_RUN_PATH:+$LD_RUN_PATH:}$KUIPER_CURRENT/lib" ;;
esac
case ":${CMAKE_PREFIX_PATH:-}:" in
*":$KUIPER_CURRENT:"*) ;;
*) CMAKE_PREFIX_PATH="$KUIPER_CURRENT${CMAKE_PREFIX_PATH:+:$CMAKE_PREFIX_PATH}" ;;
esac
case ":${VK_ADD_LAYER_PATH:-}:" in
*":$KUIPER_CURRENT/share/vulkan/explicit_layer.d:"*) ;;
*) VK_ADD_LAYER_PATH="$KUIPER_CURRENT/share/vulkan/explicit_layer.d${VK_ADD_LAYER_PATH:+:$VK_ADD_LAYER_PATH}" ;;
esac
case ":${XDG_DATA_DIRS:-}:" in
*":$KUIPER_CURRENT/share:"*) ;;
*) XDG_DATA_DIRS="${XDG_DATA_DIRS:-/usr/local/share:/usr/share}:$KUIPER_CURRENT/share" ;;
esac
export KUIPER_CURRENT PATH PKG_CONFIG_PATH CPATH LD_RUN_PATH CMAKE_PREFIX_PATH VK_ADD_LAYER_PATH XDG_DATA_DIRS
