#!/bin/bash
# run a command with all proxy env removed (sandbox proxy breaks loopback/TLS tests)
for v in $(env | grep -i -E '^(https?_proxy|all_proxy|no_proxy|yarn_https_proxy|docker_https_proxy|global_agent_[a-z_]*proxy|npm_config_(https_)?(proxy|noproxy))=' | cut -d= -f1); do unset $v; done
exec "$@"
