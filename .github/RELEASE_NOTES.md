# Photo Date Fixer 1.2.0

## English

- **Year/month folder support:** paths such as `Photos/2024/03/example.PNG` now match March 2024. Both padded and unpadded months work, including nested albums.
- **Five precision levels:** second, minute, hour, day and month. More precise rules still win.
- **Month-level refinement:** reuse the original modification time if its year and month agree; otherwise use the first day of the matched month at noon.
- New month-level result filter, counts, editable adjacent-folder matching rules, bilingual UI and automated regression tests.
- Existing user rules and EXIF overwrite/undo settings are preserved.

### Downloads

- Windows x64: portable ZIP, NSIS EXE, MSI.
- Linux x86-64: AppImage, DEB.

---

## 简体中文

- **新增年月目录匹配：** 支持 `Photos/2024/03/example.PNG`、不补零的月份以及年月目录下的多级子相册。
- **五级日期精度：** 秒 > 分钟 > 小时 > 天 > 月，优先采用更精确的匹配结果。
- **月级时间补全：** 原修改时间的年月一致时采用原修改时间，否则使用当月 1 日 12:00:00。
- 新增月级结果筛选、数量统计、相邻目录规则编辑、中英文界面与自动化回归测试。
- 保留已有用户规则、EXIF 覆盖设置及撤销功能。

### 下载

- Windows x64：Portable ZIP、NSIS EXE、MSI。
- Linux x86-64：AppImage、DEB。
