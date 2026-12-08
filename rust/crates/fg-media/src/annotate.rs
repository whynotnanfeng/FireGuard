//! 检测框绘制：直接在原始 BGR 帧上画框与标签，再由 FFmpeg 编码成 HLS。
//!
//! 内置 5x7 点阵字体，避免依赖 GDI/字体文件；非 ASCII 字符（如中文类别名）
//! 与 OpenCV `putText` 行为一致，显示为 `?`。
//!
//! 本模块已从 `fireguardd` 迁入 `fg-media`，只依赖 `fg-domain` 的检测值对象。

use fg_domain::Detection;

/// 画框输入：检测值对象 + 可选的跟踪 ID。
///
/// 标注层不依赖跟踪器；文件任务/纯检测场景 `track_id` 为 `None`，
/// 流任务由跟踪器赋值后传入。
#[derive(Debug, Clone)]
pub struct AnnotationBox {
    pub xyxy: [i32; 4],
    pub class_name: String,
    pub confidence: f32,
    pub track_id: Option<u32>,
}

impl From<&Detection> for AnnotationBox {
    fn from(det: &Detection) -> Self {
        Self {
            xyxy: det.bbox,
            class_name: det.class_name.clone(),
            confidence: det.confidence,
            track_id: None,
        }
    }
}

const FONT_SCALE: usize = 2;
const CHAR_W: usize = 5;
const CHAR_H: usize = 7;
const CHAR_SPACING: usize = 1;

fn color_for(class_name: &str) -> [u8; 3] {
    match class_name.to_ascii_lowercase().as_str() {
        "fire" => [0, 60, 255],
        "smoke" => [80, 80, 80],
        "person" => [255, 165, 0],
        "car" => [255, 0, 255],
        _ => [0, 165, 255],
    }
}

/// 在帧上绘制所有标注框。`buf` 为 BGR24 连续内存。
pub fn draw_detections(buf: &mut [u8], width: usize, height: usize, detections: &[AnnotationBox]) {
    for det in detections {
        let [x1, y1, x2, y2] = det.xyxy;
        let color = color_for(&det.class_name);
        draw_rect(buf, width, height, x1, y1, x2, y2, color, 2);

        // 标签顺序：目标 ID → 类别 → 置信度，与右侧事件面板保持一致。
        let label = match det.track_id {
            Some(id) => format!(
                "#{} {} {:.2}",
                id,
                det.class_name.to_uppercase(),
                det.confidence
            ),
            None => format!("{} {:.2}", det.class_name.to_uppercase(), det.confidence),
        };
        let text: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_graphic() || c == ' ' {
                    c
                } else {
                    '?'
                }
            })
            .collect();

        let text_w = text.chars().count() * (CHAR_W + CHAR_SPACING) * FONT_SCALE;
        let bar_h = CHAR_H * FONT_SCALE + 6;
        let bar_top = (y1 - bar_h as i32).max(0);
        // 靠右边界的框要左移标签，否则 "#2 FIRE 0.83" 会被画面边缘裁成 "#2"。
        let bar_w = text_w as i32 + 8;
        let bar_left = if x1 + bar_w > width as i32 {
            (width as i32 - bar_w).max(0)
        } else {
            x1.max(0)
        };
        fill_rect(
            buf,
            width,
            height,
            bar_left,
            bar_top,
            (bar_left + bar_w).min(width as i32),
            bar_top + bar_h as i32,
            color,
        );
        draw_text(
            buf,
            width,
            height,
            bar_left + 4,
            bar_top + 3,
            &text,
            [255, 255, 255],
        );
    }
}

// 绘制原语需要同时接收缓冲区、尺寸、两个角和颜色；拆成结构体只会在热路径上加一次解构。
#[allow(clippy::too_many_arguments)]
fn fill_rect(
    buf: &mut [u8],
    width: usize,
    height: usize,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: [u8; 3],
) {
    let xs = x1.clamp(0, width as i32);
    let xe = x2.clamp(0, width as i32);
    let ys = y1.clamp(0, height as i32);
    let ye = y2.clamp(0, height as i32);
    for y in ys..ye {
        let row = y as usize * width * 3;
        for x in xs..xe {
            let idx = row + x as usize * 3;
            buf[idx] = color[0];
            buf[idx + 1] = color[1];
            buf[idx + 2] = color[2];
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rect(
    buf: &mut [u8],
    width: usize,
    height: usize,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: [u8; 3],
    thickness: i32,
) {
    fill_rect(buf, width, height, x1, y1, x2, y1 + thickness, color);
    fill_rect(buf, width, height, x1, y2 - thickness, x2, y2, color);
    fill_rect(buf, width, height, x1, y1, x1 + thickness, y2, color);
    fill_rect(buf, width, height, x2 - thickness, y1, x2, y2, color);
}

fn draw_text(
    buf: &mut [u8],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    text: &str,
    color: [u8; 3],
) {
    let mut cursor = x;
    for ch in text.chars() {
        let Some(glyph) = glyph(ch) else {
            cursor += ((CHAR_W + CHAR_SPACING) * FONT_SCALE) as i32;
            continue;
        };
        for (col, bits) in glyph.iter().enumerate() {
            for row in 0..CHAR_H {
                if bits & (1 << row) == 0 {
                    continue;
                }
                let px = cursor + (col * FONT_SCALE) as i32;
                let py = y + (row * FONT_SCALE) as i32;
                fill_rect(
                    buf,
                    width,
                    height,
                    px,
                    py,
                    px + FONT_SCALE as i32,
                    py + FONT_SCALE as i32,
                    color,
                );
            }
        }
        cursor += ((CHAR_W + CHAR_SPACING) * FONT_SCALE) as i32;
    }
}

/// 5x7 点阵字库，每列一个字节，最低位为最上面一行。
fn glyph(c: char) -> Option<[u8; 5]> {
    let g = match c.to_ascii_uppercase() {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00],
        '0' => [0x3E, 0x51, 0x49, 0x45, 0x3E],
        '1' => [0x00, 0x42, 0x7F, 0x40, 0x00],
        '2' => [0x42, 0x61, 0x51, 0x49, 0x46],
        '3' => [0x21, 0x41, 0x45, 0x4B, 0x31],
        '4' => [0x18, 0x14, 0x12, 0x7F, 0x10],
        '5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        '6' => [0x3C, 0x4A, 0x49, 0x49, 0x30],
        '7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        '8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        '9' => [0x06, 0x49, 0x49, 0x29, 0x1E],
        'A' => [0x7E, 0x11, 0x11, 0x11, 0x7E],
        'B' => [0x7F, 0x49, 0x49, 0x49, 0x36],
        'C' => [0x3E, 0x41, 0x41, 0x41, 0x22],
        'D' => [0x7F, 0x41, 0x41, 0x22, 0x1C],
        'E' => [0x7F, 0x49, 0x49, 0x49, 0x41],
        'F' => [0x7F, 0x09, 0x09, 0x09, 0x01],
        'G' => [0x3E, 0x41, 0x49, 0x49, 0x7A],
        'H' => [0x7F, 0x08, 0x08, 0x08, 0x7F],
        'I' => [0x00, 0x41, 0x7F, 0x41, 0x00],
        'J' => [0x20, 0x40, 0x41, 0x3F, 0x01],
        'K' => [0x7F, 0x08, 0x14, 0x22, 0x41],
        'L' => [0x7F, 0x40, 0x40, 0x40, 0x40],
        'M' => [0x7F, 0x02, 0x0C, 0x02, 0x7F],
        'N' => [0x7F, 0x04, 0x08, 0x10, 0x7F],
        'O' => [0x3E, 0x41, 0x41, 0x41, 0x3E],
        'P' => [0x7F, 0x09, 0x09, 0x09, 0x06],
        'Q' => [0x3E, 0x41, 0x51, 0x21, 0x5E],
        'R' => [0x7F, 0x09, 0x19, 0x29, 0x46],
        'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        'T' => [0x01, 0x01, 0x7F, 0x01, 0x01],
        'U' => [0x3F, 0x40, 0x40, 0x40, 0x3F],
        'V' => [0x1F, 0x20, 0x40, 0x20, 0x1F],
        'W' => [0x3F, 0x40, 0x38, 0x40, 0x3F],
        'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        '.' => [0x00, 0x60, 0x60, 0x00, 0x00],
        ':' => [0x00, 0x36, 0x36, 0x00, 0x00],
        '#' => [0x14, 0x7F, 0x14, 0x7F, 0x14],
        '%' => [0x23, 0x13, 0x08, 0x64, 0x62],
        '-' => [0x08, 0x08, 0x08, 0x08, 0x08],
        '_' => [0x40, 0x40, 0x40, 0x40, 0x40],
        '/' => [0x20, 0x10, 0x08, 0x04, 0x02],
        '(' => [0x00, 0x1C, 0x22, 0x41, 0x00],
        ')' => [0x00, 0x41, 0x22, 0x1C, 0x00],
        '?' => [0x02, 0x01, 0x51, 0x09, 0x06],
        ',' => [0x00, 0x50, 0x30, 0x00, 0x00],
        _ => return None,
    };
    Some(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: usize, height: usize) -> Vec<u8> {
        vec![0u8; width * height * 3]
    }

    fn pixel(buf: &[u8], width: usize, x: usize, y: usize) -> [u8; 3] {
        let index = (y * width + x) * 3;
        [buf[index], buf[index + 1], buf[index + 2]]
    }

    fn annotation(xyxy: [i32; 4], class_name: &str, track_id: Option<u32>) -> AnnotationBox {
        AnnotationBox {
            xyxy,
            class_name: class_name.to_string(),
            confidence: 0.9,
            track_id,
        }
    }

    #[test]
    fn empty_detections_leave_frame_untouched() {
        let mut buf = frame(64, 48);
        let original = buf.clone();
        draw_detections(&mut buf, 64, 48, &[]);
        assert_eq!(buf, original);
    }

    #[test]
    fn draws_box_border_and_label_without_touching_interior() {
        let mut buf = frame(100, 80);
        draw_detections(
            &mut buf,
            100,
            80,
            &[annotation([10, 20, 50, 60], "fire", Some(7))],
        );

        // 边框像素使用 fire 的固定颜色。
        assert_eq!(pixel(&buf, 100, 10, 20), [0, 60, 255]);
        assert_eq!(pixel(&buf, 100, 50 - 1, 60 - 1), [0, 60, 255]);
        // 框内部保持原样，避免误把整个区域填成实心。
        assert_eq!(pixel(&buf, 100, 30, 40), [0, 0, 0]);
        // 标签条画在框上方，必然有非黑像素。
        assert!(buf[..100 * 20 * 3].iter().any(|byte| *byte != 0));
    }

    #[test]
    fn clamps_boxes_and_labels_at_frame_edges() {
        let mut buf = frame(20, 20);
        // 右边界框 + 超长标签 + 负坐标框：都不能越界 panic。
        draw_detections(
            &mut buf,
            20,
            20,
            &[
                annotation([18, 10, 19, 15], "fire", Some(123)),
                annotation([-5, -5, 4, 4], "smoke", None),
            ],
        );
        assert_eq!(buf.len(), 20 * 20 * 3);
        assert!(buf.iter().any(|byte| *byte != 0), "至少应画出边框");
    }

    #[test]
    fn non_ascii_labels_are_replaced_with_question_marks() {
        let mut buf = frame(80, 60);
        // 点阵字库只含 ASCII；中文必须降级为 '?' 而不是丢弃整条标签。
        draw_detections(
            &mut buf,
            80,
            60,
            &[annotation([5, 30, 40, 50], "火焰", None)],
        );
        assert!(buf.iter().any(|byte| *byte != 0), "标签条仍应绘制");
    }
}
