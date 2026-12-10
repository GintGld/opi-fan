#!/bin/sh
# Called by systemd after fand stops for any reason (clean exit or crash).
# Sets the pin 7 fan (PWM14, febf0020.pwm) to full speed.
ch=""
for chip in /sys/class/pwm/pwmchip*; do
    case "$(readlink -f "$chip")" in
        *febf0020.pwm*) ch="$chip/pwm0" ;;
    esac
done
[ -n "$ch" ] && [ -d "$ch" ] || exit 0

period=$(cat "$ch/period" 2>/dev/null || echo 0)
if [ "$period" -le 0 ] 2>/dev/null; then
    echo 0 > "$ch/enable"
    period=40000
    echo "$period" > "$ch/period"
fi
# fand configures "normal" polarity. If the kernel refused that and the
# channel is still "inversed", fand was inverting in software, so full
# speed is a duty of 0.
if [ "$(cat "$ch/polarity" 2>/dev/null)" = "inversed" ]; then
    echo 0 > "$ch/duty_cycle"
else
    echo "$period" > "$ch/duty_cycle"
fi
echo 1 > "$ch/enable"
exit 0
