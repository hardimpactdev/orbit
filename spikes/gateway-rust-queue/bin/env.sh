# Spike environment: a throwaway ORBIT_HOME and the Gateway queue on the local Valkey (db 1).
export SPIKE_HOME=${SPIKE_HOME:-/tmp/spike/home}
export ORBIT_HOME=$SPIKE_HOME
export DB_DATABASE=${DB_DATABASE:-$SPIKE_HOME/gateway.sqlite}
export SPIKE_REDIS_PORT=${SPIKE_REDIS_PORT:-6379}
export SPIKE_REDIS_URL=redis://127.0.0.1:$SPIKE_REDIS_PORT/1
export APP_KEY=${APP_KEY:-base64:c3Bpa2Utb25seS1rZXktbm90LWZvci1wcm9kdWN0aW9uIQ==}
export APP_ENV=local
export LOG_CHANNEL=single
export ORBIT_GATEWAY_QUEUE_CONNECTION=gateway-queue
export ORBIT_GATEWAY_QUEUE_REDIS_DATABASE=1
export ORBIT_RELEASE_ALERT_WEBHOOK_URL=${ORBIT_RELEASE_ALERT_WEBHOOK_URL:-http://127.0.0.1:18080/hook}
export ORBIT_RELEASE_ALERT_WEBHOOK_SECRET=${ORBIT_RELEASE_ALERT_WEBHOOK_SECRET:-spike-secret}
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost
export GATEWAY=/srv/workspace/apps/gateway
