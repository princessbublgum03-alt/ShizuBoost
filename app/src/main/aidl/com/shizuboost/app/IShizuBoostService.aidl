package com.shizuboost.app;

interface IShizuBoostService {
    // Official Shizuku UserService destroy transaction code
    void destroy() = 16777114;

    boolean isDaemonRunning();
    String startDaemon(String nativeBinaryPath, String configContent, String gamelistContent, boolean overwriteConfig);
    String stopDaemon();
    String readLogs();
    String readConfig();
    String saveConfig(String content);
}
