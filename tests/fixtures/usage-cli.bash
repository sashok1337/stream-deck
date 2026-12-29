# Synthetic CLI for tests only. No shell is used by the dashboard.
set -eu
[[ -t 0 && -t 1 ]]
printf '%s' "$$" > pid
if [[ ${NEO_TEST_TIMEOUT:-} = yes ]]; then
    trap '' TERM
    exec sleep 8
fi
stty -icanon -echo
printf '\033[32m❯ \033[0m'
IFS= read -r -n 6 command
[[ $command = /usage ]]
printf '/usage\r\n ❯ /usage    Show session and plan usage limits\r\n'
IFS= read -r key
[[ -z $key ]]
printf '\033[2J\033[HLoading usage…'
sleep 0.1
printf '\033[2J\033[HCurrent session\r\n ▌ 16%% used\r\n Resets %s (UTC)\r\n' "$1"
printf 'Current week (all models)\r\n ▌ 92%% used\r\n Resets %s (UTC)\r\n' "$2"
sleep 8
