# 思库品牌源文件

这里是桌面端和安装器使用的品牌矢量源。

## 文件

| 文件 | 用途 |
|---|---|
| `siku-mark.svg` | 主标识，透明星孔；桌面/任务栏/窗口/网站 |
| `siku-mark-solid.svg` | 实心星版，用于不能透底的场合 |
| `siku-spark.svg` | 单色星芒，`currentColor`；托盘/内联装饰 |
| `siku-bleed.svg` | 满幅版，用于系统裁切/maskable |
| `siku-lockup.svg` | 标识 + 思库 \| Siku 横向组合 |
| `favicon.svg` | 浏览器 favicon |

## 色值

- `#24D3BC` 渐变起点（青）
- `#2B9BFF` 中间色（蓝）
- `#4A63F5` 渐变终点（靛）
- `#1B1E26` 深色底

默认主题与浅色主题的主色使用品牌蓝 `#2B9BFF`；浅色主题使用更深一档的 `#4A63F5`。护眼绿等主题使用各自的主题主色；用户也可以在“外观 → 主色”中覆盖主色。
成功/警告/危险仍保留语义色，不随品牌主色或用户主色变化。

## 生成产物

- 应用图标：`src-tauri/icons/`
- Windows 安装器图片：`src-tauri/nsis/sidebar.bmp`、`src-tauri/nsis/header.bmp`
- 启动页/引导页/浏览器：`public/splash-logo.svg`、`public/favicon.svg`

Windows ICO 与 macOS ICNS 使用品牌包提供的多尺寸版本。桌面 PNG 和各平台 Square/Store 资源由 `siku-mark.svg` 或品牌包的高分辨率导出生成。
