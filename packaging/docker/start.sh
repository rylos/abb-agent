#!/bin/sh
# What the container runs: waits until the machine is paired, then the agent.
if [ ! -e /var/lib/abb-agent/state.json ]; then
    echo "not paired yet: docker exec -it abb-agent abb-agent connect -a <nas> -u <user>"
    until [ -e /var/lib/abb-agent/state.json ]; do sleep 2; done
fi
# In the background, like abb-agent.service: Nice=10, IOSchedulingPriority=7.
exec nice -n 10 ionice -c 2 -n 7 abb-agent daemon
