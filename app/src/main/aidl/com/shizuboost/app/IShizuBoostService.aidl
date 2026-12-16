package com.shizuboost.app;

interface IShizuBoostService {
    // Official Shizuku UserService destroy transaction code
    void destroy() = 16777114;

    boolean isDaemonRunning() = 1;
    String startDaemon(String nativeBinaryPath, String configContent, String gamelistContent, boolean overwriteConfig) = 2;
    String stopDaemon() = 3;
    String readLogs() = 4;
    String readConfig() = 5;
    String saveConfig(String content) = 6;
    String getSessionToken() = 7;
    int getWebUiPort() = 8;
}
