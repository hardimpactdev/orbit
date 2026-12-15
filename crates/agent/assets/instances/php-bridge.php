<?php
// The service owns this guard for its lifetime. Only the optional, verified archive can change.
if (PHP_SAPI !== 'frankenphp' || isset($_SERVER['FRANKENPHP_WORKER'])
    || getenv('PHP_DATA_BRIDGE') === 'off' || defined('PHP_DATA_BRIDGE_VERSION')) {
    return;
}

(static function (): void {
    $archive = '__ARCHIVE__';
    try {
        if (@hash_file('sha256', $archive) !== '__SHA256__') {
            error_log('[php-data-bridge] unavailable or invalid archive');
            return;
        }
        @require_once 'phar://'.$archive.'/bridge/prepend.php';
    } catch (Throwable) {
        error_log('[php-data-bridge] cannot load archive');
    }
})();
