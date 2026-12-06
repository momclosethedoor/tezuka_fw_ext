#!/bin/sh
set -eu
common=$(cd "$(dirname "$0")" && pwd)
board=$1

render() {
    if [ "$board" = nano ]; then
        sed '/^std\(in\|out\|err\)=/s/,usbacm//g' "$common/uboot-env.txt"
    else
        cat "$common/uboot-env.txt"
    fi
}

if [ "${2:-}" = --config ]; then
    env_file=$common/uboot-env.txt
    if [ "$board" = nano ]; then
        env_file=$common/uboot-env-nano.generated.txt
        render >"$env_file"
    fi
    {
        echo 'CONFIG_USE_DEFAULT_ENV_FILE=y'
        printf 'CONFIG_DEFAULT_ENV_FILE="%s"\n' "$env_file"
    } >"$common/uboot-env.config"
else
    render
fi
