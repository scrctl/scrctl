use clap::Command;

pub(crate) fn localize_chinese(mut command: Command, traditional: bool) -> Command {
    let zh = |cn: &'static str, hant: &'static str| if traditional { hant } else { cn };
    command = command
        .about(zh("iOS 屏幕镜像与控制", "iOS 螢幕鏡像輸出與控制"))
        .help_template(zh(
            "{about-with-newline}\n用法：{usage}\n\n选项：\n{all-args}{after-help}",
            "{about-with-newline}\n用法：{usage}\n\n選項：\n{all-args}{after-help}",
        ))
        .after_help(zh(
            "不带参数时镜像已连接的设备。鼠标左键发送触摸，按住 Ctrl 拖动可模拟双指。\n\
             普通按键使用手机的键盘布局和输入法。MOD 默认是左 Alt 或左 Super。\n\
             MOD+Q 退出，MOD+F 或 F11 切换全屏，MOD+V 粘贴。\n\
             MOD+H 回主屏，MOD+P 锁屏，MOD+Up/Down 调节音量。\n\
             MOD+G 恢复实际尺寸，MOD+W 去除留边。\n\
             MOD+Left/Right 旋转显示，MOD+R 请求旋转设备，MOD+Shift+方向键翻转显示。\n\
             MOD+Z 暂停或刷新画面，MOD+Shift+Z 恢复播放。\n\
             默认在电脑播放音频，--audio-dup 可让手机同时播放。\n\
             无线连接需要配对。--help 和 --version 不会连接设备。",
            "不帶參數時鏡像輸出已連線裝置的畫面。滑鼠左鍵傳送觸控，按住 Ctrl 拖曳可模擬雙指。\n\
             普通按鍵使用手機的鍵盤設定和輸入法。MOD 預設是左 Alt 或左 Super。\n\
             MOD+Q 結束，MOD+F 或 F11 切換全螢幕，MOD+V 貼上。\n\
             MOD+H 回主畫面，MOD+P 鎖定螢幕，MOD+Up/Down 調節音量。\n\
             MOD+G 恢復實際尺寸，MOD+W 去除留邊。\n\
             MOD+Left/Right 旋轉顯示，MOD+R 請求旋轉裝置，MOD+Shift+方向鍵翻轉顯示。\n\
             MOD+Z 暫停或重新整理畫面，MOD+Shift+Z 恢復播放。\n\
             預設在電腦播放音訊，--audio-dup 可讓手機同時播放。\n\
             無線連線需要配對。--help 和 --version 不會連線裝置。",
        ));
    for (id, description) in [
        ("help", zh("显示帮助", "顯示說明")),
        ("version", zh("显示版本", "顯示版本")),
        (
            "lang",
            zh(
                "消息语言，可用 auto、en、zh-CN、zh-Hant、zh-TW、zh-HK、zh-MO",
                "訊息語言，可用 auto、en、zh-CN、zh-Hant、zh-TW、zh-HK、zh-MO",
            ),
        ),
        ("serial", zh("按 UDID 选择设备", "按 UDID 選擇裝置")),
        (
            "wifi",
            zh(
                "指定局域网地址，或用 auto 自动发现已配对设备",
                "指定區域網路位址，或用 auto 自動發現已配對裝置",
            ),
        ),
        (
            "wifi_port",
            zh(
                "指定手动连接的 RemotePairing 端口",
                "指定手動連線的 RemotePairing 連接埠",
            ),
        ),
        (
            "pair",
            zh(
                "通过 USB 配对，或加 --wifi auto 通过配对码配对",
                "透過 USB 配對，或加 --wifi auto 透過配對碼配對",
            ),
        ),
        (
            "pairing_timeout",
            zh("配对超时，单位为毫秒", "配對逾時，單位為毫秒"),
        ),
        (
            "repair_pairing",
            zh(
                "允许替换不完整或失效的 USB 配对记录",
                "允許替換不完整或失效的 USB 配對記錄",
            ),
        ),
        (
            "list_devices",
            zh("列出 USB 和无线设备", "列出 USB 和無線裝置"),
        ),
        (
            "discovery_timeout",
            zh(
                "无线发现超时，单位为毫秒。0 表示只列出 USB",
                "無線發現逾時，單位為毫秒。0 表示只列出 USB",
            ),
        ),
        ("list_apps", zh("列出设备应用", "列出裝置上的 App")),
        ("copy", zh("写入设备剪贴板并退出", "寫入裝置剪貼簿並結束")),
        ("paste", zh("读取设备剪贴板", "讀取裝置剪貼簿")),
        (
            "download_ddi",
            zh("下载并验证开发者磁盘镜像", "下載並驗證開發人員磁碟映像檔"),
        ),
        (
            "install_ddi",
            zh("下载并挂载开发者磁盘镜像", "下載並掛載開發人員磁碟映像檔"),
        ),
        (
            "replace_ddi",
            zh(
                "替换已经挂载的开发者磁盘镜像",
                "替換已經掛載的開發人員磁碟映像檔",
            ),
        ),
        (
            "ddi_install_timeout",
            zh("DDI 安装超时，单位为秒", "DDI 安裝逾時，單位為秒"),
        ),
        (
            "ddi_system_version",
            zh(
                "离线下载 DDI 时指定的系统版本",
                "離線下載 DDI 時指定的系統版本",
            ),
        ),
        (
            "ddi_product_type",
            zh(
                "离线下载 DDI 时用于验证清单的机型",
                "離線下載 DDI 時用於驗證清單的機型",
            ),
        ),
        ("ddi_directory", zh("DDI 缓存目录", "DDI 快取目錄")),
        (
            "ddi_download_timeout",
            zh("DDI 下载超时，单位为秒", "DDI 下載逾時，單位為秒"),
        ),
        (
            "record",
            zh(
                "录制为 MP4、MKV 或裸 HEVC，默认按文件扩展名选择",
                "錄製為 MP4、MKV 或裸 HEVC，預設按檔案擴展名選擇",
            ),
        ),
        ("record_format", zh("覆盖录制文件格式", "覆蓋錄製檔案格式")),
        (
            "record_orientation",
            zh(
                "设置 MP4/MKV 容器顺时针旋转角度",
                "設定 MP4/MKV 容器順時針旋轉角度",
            ),
        ),
        (
            "start_app",
            zh(
                "启动应用。? 按名称前缀查找，+ 结束旧实例",
                "啟動應用。? 按名稱前綴尋找，+ 結束舊實例",
            ),
        ),
        ("no_control", zh("关闭设备控制", "關閉裝置控制")),
        (
            "shortcut_mod",
            zh(
                "设置快捷键修饰键，可用逗号分隔多个值",
                "設定快捷鍵修飾鍵，可用逗號分隔多個值",
            ),
        ),
        (
            "test_button",
            zh(
                "发送屏幕锁定、主屏、音量或静音按键",
                "傳送螢幕鎖定、主畫面、音量或靜音按鍵",
            ),
        ),
        (
            "test_touch",
            zh(
                "发送一条归一化坐标指定的滑动后退出",
                "傳送一條歸一化座標指定的滑動後結束",
            ),
        ),
        (
            "test_type",
            zh(
                "向当前设备文本框发送 ASCII 字符",
                "向目前裝置文字框傳送 ASCII 字元",
            ),
        ),
        (
            "test_degrade",
            zh(
                "到指定秒数时交替触发截图降级与串流恢复",
                "到指定秒數時交替觸發螢幕截圖降級與串流恢復",
            ),
        ),
        ("stats", zh("每秒输出统计", "每秒輸出統計")),
        ("debug_input", zh("输出输入坐标", "輸出輸入座標")),
        ("debug_net", zh("启用网络隧道诊断", "啟用網路通道診斷")),
        (
            "verify",
            zh(
                "读取指定帧的窗口内容并保存为 BMP",
                "讀取指定影格的視窗內容並儲存為 BMP",
            ),
        ),
        ("window_title", zh("窗口标题", "視窗標題")),
        (
            "window_x",
            zh("窗口横向位置，auto 表示居中", "視窗橫向位置，auto 表示居中"),
        ),
        (
            "window_y",
            zh("窗口纵向位置，auto 表示居中", "視窗縱向位置，auto 表示居中"),
        ),
        (
            "window_width",
            zh("窗口宽度，0 表示自动计算", "視窗寬度，0 表示自動計算"),
        ),
        (
            "window_height",
            zh("窗口高度，0 表示自动计算", "視窗高度，0 表示自動計算"),
        ),
        ("window_borderless", zh("使用无边框窗口", "使用無邊框視窗")),
        (
            "background_color",
            zh(
                "窗口留边颜色，使用 RGB 或 RRGGBB",
                "視窗留邊顏色，使用 RGB 或 RRGGBB",
            ),
        ),
        ("always_on_top", zh("保持窗口置顶", "保持視窗置頂")),
        (
            "render_driver",
            zh("指定 SDL 渲染驱动", "指定 SDL 渲染驅動程式"),
        ),
        (
            "disable_screensaver",
            zh("运行时阻止本地屏幕休眠", "執行時阻止本機螢幕休眠"),
        ),
        ("fullscreen", zh("以全屏启动", "以全螢幕啟動")),
        ("no_window", zh("无窗口运行", "無視窗執行")),
        (
            "scale",
            zh(
                "指定大于零的窗口缩放倍数，默认适配屏幕",
                "指定大於零的視窗縮放倍數，預設配合螢幕",
            ),
        ),
        (
            "crop",
            zh(
                "按 WxH+X+Y 或 W:H:X:Y 裁剪显示画面",
                "按 WxH+X+Y 或 W:H:X:Y 裁剪顯示畫面",
            ),
        ),
        (
            "orientation",
            zh(
                "同时设置显示和录制方向，auto 只重置显示",
                "同時設定顯示和錄製方向，auto 只重置顯示",
            ),
        ),
        (
            "display_orientation",
            zh("设置显示方向或翻转", "設定顯示方向或翻轉"),
        ),
        ("no_audio", zh("关闭音频采集", "關閉音訊擷取")),
        (
            "no_audio_playback",
            zh(
                "关闭电脑端播放，录制 MP4/MKV 时仍可写入音频",
                "關閉電腦端播放，錄製 MP4/MKV 時仍可寫入音訊",
            ),
        ),
        (
            "audio_dup",
            zh("电脑转发音频时保留手机播放", "電腦轉發音訊時保留手機播放"),
        ),
        (
            "audio_buffer",
            zh("音频缓冲时长，单位为毫秒", "音訊緩衝時長，單位為毫秒"),
        ),
        ("no_video", zh("关闭视频采集", "關閉影片擷取")),
        (
            "no_video_playback",
            zh(
                "关闭视频显示，仍可录制编码视频",
                "關閉影片顯示，仍可錄製編碼影片",
            ),
        ),
        (
            "no_playback",
            zh(
                "关闭电脑端音视频播放，保留选定的录制轨道",
                "關閉電腦端影音播放，保留選定的錄製軌道",
            ),
        ),
        (
            "video_source",
            zh("选择实时视频或截图轮询", "選擇即時影片或螢幕截圖輪詢"),
        ),
        ("hw_decode", zh("使用视频硬件解码", "使用影片硬體解碼")),
        ("no_hw_decode", zh("使用视频软件解码", "使用影片軟體解碼")),
        (
            "video_bit_rate",
            zh(
                "请求设备编码码率上限，支持 K 或 M 后缀",
                "請求裝置編碼位元率上限，支援 K 或 M 後綴",
            ),
        ),
        (
            "max_fps",
            zh(
                "限制接收端输出帧率，0 表示不限",
                "限制接收端輸出影格率，0 表示不限",
            ),
        ),
        (
            "time_limit",
            zh("限制运行秒数，0 表示不限", "限制執行秒數，0 表示不限"),
        ),
        (
            "exit_after",
            zh(
                "收到指定帧数后退出，0 表示不限",
                "收到指定影格數後結束，0 表示不限",
            ),
        ),
    ] {
        command = command.mut_arg(id, |arg| arg.help(description));
    }
    command
}
