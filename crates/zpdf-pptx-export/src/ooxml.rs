//! OOXML PowerPoint (.pptx) file generation.
//!
//! A .pptx file is a ZIP archive containing XML files following the Office Open XML standard.

use std::io::{Cursor, Write};
use zip::write::{FileOptions, ZipWriter};
use zip::CompressionMethod;

use crate::{PptxPresentation, PptxSlide, SlideElement};

/// Write a PowerPoint presentation to bytes.
pub struct PptxWriter {
    presentation: PptxPresentation,
}

impl PptxWriter {
    pub fn new(mut presentation: PptxPresentation) -> Self {
        // slide generation numbers images per slide, but the media part name
        // is presentation-wide. Renumber here so two pages both using
        // "image1.png" do not produce duplicate ZIP members (or one slide
        // pointing at another slide's picture).
        let mut next = 0usize;
        for slide in &mut presentation.slides {
            for element in &mut slide.elements {
                if let SlideElement::Image { image_id, .. } = element.base_mut() {
                    next += 1;
                    *image_id = format!("image{next}");
                }
            }
        }
        Self { presentation }
    }

    /// Generate the .pptx file as bytes.
    pub fn write_to_bytes(&self) -> zpdf_core::Result<Vec<u8>> {
        let mut buffer = Cursor::new(Vec::new());
        let mut zip = ZipWriter::new(&mut buffer);

        let options: FileOptions<()> = FileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o644);

        // Write [Content_Types].xml
        zip.start_file("[Content_Types].xml", options)
            .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
        zip.write_all(self.generate_content_types().as_bytes())
            .map_err(zpdf_core::Error::Io)?;

        // Write _rels/.rels
        zip.start_file("_rels/.rels", options)
            .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
        zip.write_all(self.generate_root_rels().as_bytes())
            .map_err(zpdf_core::Error::Io)?;

        // Write ppt/presentation.xml
        zip.start_file("ppt/presentation.xml", options)
            .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
        zip.write_all(self.generate_presentation_xml().as_bytes())
            .map_err(zpdf_core::Error::Io)?;

        // Write ppt/_rels/presentation.xml.rels
        zip.start_file("ppt/_rels/presentation.xml.rels", options)
            .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
        zip.write_all(self.generate_presentation_rels().as_bytes())
            .map_err(zpdf_core::Error::Io)?;

        // All PDF pages share one blank layout, with no inherited artwork.
        for (name, xml) in [
            ("ppt/slideMasters/slideMaster1.xml", SLIDE_MASTER),
            ("ppt/slideMasters/_rels/slideMaster1.xml.rels", MASTER_RELS),
            ("ppt/slideLayouts/slideLayout1.xml", SLIDE_LAYOUT),
            ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", LAYOUT_RELS),
            ("ppt/theme/theme1.xml", THEME),
        ] {
            zip.start_file(name, options)
                .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
            zip.write_all(xml.as_bytes())
                .map_err(zpdf_core::Error::Io)?;
        }

        // Write each slide
        for (idx, slide) in self.presentation.slides.iter().enumerate() {
            let slide_num = idx + 1;

            // Write ppt/slides/slide{N}.xml
            zip.start_file(format!("ppt/slides/slide{}.xml", slide_num), options)
                .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
            zip.write_all(self.generate_slide_xml(slide, slide_num).as_bytes())
                .map_err(zpdf_core::Error::Io)?;

            // Write ppt/slides/_rels/slide{N}.xml.rels
            zip.start_file(
                format!("ppt/slides/_rels/slide{}.xml.rels", slide_num),
                options,
            )
            .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
            zip.write_all(self.generate_slide_rels(slide).as_bytes())
                .map_err(zpdf_core::Error::Io)?;

            // Write embedded images
            for elem in &slide.elements {
                if let SlideElement::Image {
                    image_data,
                    image_id,
                    ..
                } = elem.base()
                {
                    zip.start_file(format!("ppt/media/{}.png", image_id), options)
                        .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;
                    zip.write_all(image_data).map_err(zpdf_core::Error::Io)?;
                }
            }
        }

        zip.finish()
            .map_err(|e| zpdf_core::Error::Io(std::io::Error::other(e)))?;

        Ok(buffer.into_inner())
    }

    fn generate_content_types(&self) -> String {
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
  <Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
  <Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
"#,
        );

        for i in 1..=self.presentation.slides.len() {
            xml.push_str(&format!(
                r#"  <Override PartName="/ppt/slides/slide{}.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
"#,
                i
            ));
        }

        xml.push_str("</Types>");
        xml
    }

    fn generate_root_rels(&self) -> String {
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#.to_string()
    }

    fn generate_presentation_xml(&self) -> String {
        let mut xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:sldMasterIdLst>
    <p:sldMasterId id="2147483648" r:id="rIdMaster"/>
  </p:sldMasterIdLst>
  <p:sldIdLst>
"#.to_string();

        for i in 1..=self.presentation.slides.len() {
            xml.push_str(&format!(
                r#"    <p:sldId id="{}" r:id="rId{}"/>
"#,
                255 + i,
                i
            ));
        }

        xml.push_str(&format!(
            r#"  </p:sldIdLst>
  <p:sldSz cx="{}" cy="{}"/>
  <p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#,
            self.presentation.width_emu, self.presentation.height_emu
        ));
        xml
    }

    fn generate_presentation_rels(&self) -> String {
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdMaster" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="slideMasters/slideMaster1.xml"/>
  <Relationship Id="rIdTheme" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
"#,
        );

        for i in 1..=self.presentation.slides.len() {
            xml.push_str(&format!(
                r#"  <Relationship Id="rId{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide{}.xml"/>
"#,
                i, i
            ));
        }

        xml.push_str("</Relationships>");
        xml
    }

    fn generate_slide_xml(&self, slide: &PptxSlide, _slide_num: usize) -> String {
        let mut xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:nvGrpSpPr>
        <p:cNvPr id="1" name=""/>
        <p:cNvGrpSpPr/>
        <p:nvPr/>
      </p:nvGrpSpPr>
      <p:grpSpPr>
        <a:xfrm>
          <a:off x="0" y="0"/>
          <a:ext cx="0" cy="0"/>
          <a:chOff x="0" y="0"/>
          <a:chExt cx="0" cy="0"/>
        </a:xfrm>
      </p:grpSpPr>
"#.to_string();

        for (shape_id, elem) in (2..).zip(slide.elements.iter()) {
            xml.push_str(&self.generate_shape_xml(elem, shape_id));
        }

        xml.push_str(
            r#"    </p:spTree>
  </p:cSld>
  <p:clrMapOvr>
    <a:masterClrMapping/>
  </p:clrMapOvr>
</p:sld>"#,
        );
        xml
    }

    fn generate_shape_xml(&self, elem: &SlideElement, id: usize) -> String {
        self.generate_shape_xml_with_alpha(elem, id, 1.0)
    }

    fn generate_shape_xml_with_alpha(&self, elem: &SlideElement, id: usize, alpha: f32) -> String {
        let alpha_pct = alpha_to_ooxml_pct(alpha);
        match elem {
            SlideElement::GradientFill { element, fill } => {
                let mut gs_xml = String::new();
                for stop in &fill.stops {
                    let stop_alpha = if stop.alpha.is_finite() {
                        (alpha * stop.alpha.clamp(0.0, 1.0)).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let stop_pct = alpha_to_ooxml_pct(stop_alpha);
                    gs_xml.push_str(&format!(
                        "              <a:gs pos=\"{}\">{}</a:gs>\n",
                        stop.position_100000.min(100_000),
                        srgb_clr_xml(stop.rgb, stop_pct)
                    ));
                }
                let grad_xml = format!(
                    "          <a:gradFill rotWithShape=\"1\">\n            <a:gsLst>\n{gs_xml}            </a:gsLst>\n            <a:lin ang=\"{}\" scaled=\"0\"/>\n          </a:gradFill>\n",
                    fill.angle_60000.rem_euclid(21_600_000)
                );
                self.generate_shape_xml_with_alpha(element, id, alpha)
                    .replacen("          <a:noFill/>\n", &grad_xml, 1)
            }
            SlideElement::Transformed {
                element,
                rotation_degrees,
                flip_h,
                flip_v,
            } => {
                let rotation = if rotation_degrees.is_finite() {
                    (rotation_degrees.rem_euclid(360.0) * 60_000.0).round() as i64
                } else {
                    0
                };
                self.generate_shape_xml_with_alpha(element, id, alpha)
                    .replacen(
                        "<a:xfrm>",
                        &format!(
                            "<a:xfrm rot=\"{rotation}\" flipH=\"{}\" flipV=\"{}\">",
                            u8::from(*flip_h),
                            u8::from(*flip_v)
                        ),
                        1,
                    )
            }
            SlideElement::Opacity {
                element,
                alpha: inner_alpha,
            } => {
                let combined = if inner_alpha.is_finite() {
                    alpha * inner_alpha.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                self.generate_shape_xml_with_alpha(element, id, combined)
            }
            SlideElement::TextBox {
                text,
                fit_to_ink,
                x_emu,
                y_emu,
                width_emu,
                height_emu,
                font_family,
                font_size_pt,
                color_rgb,
                bold,
                italic,
            } => {
                let color_xml = srgb_clr_xml(*color_rgb, alpha_pct);
                let font_size_hpt = (font_size_pt * 100.0) as i64; // hundredths of a point
                let bold_attr = if *bold { r#" b="1""# } else { "" };
                let italic_attr = if *italic { r#" i="1""# } else { "" };
                let fit = if *fit_to_ink {
                    r#"<a:prstTxWarp prst="textPlain"><a:avLst/></a:prstTxWarp><a:noAutofit/>"#
                } else {
                    "<a:spAutoFit/>"
                };

                format!(
                    r#"      <p:sp>
        <p:nvSpPr>
          <p:cNvPr id="{}" name="TextBox {}"/>
          <p:cNvSpPr txBox="1"/>
          <p:nvPr/>
        </p:nvSpPr>
        <p:spPr>
          <a:xfrm>
            <a:off x="{}" y="{}"/>
            <a:ext cx="{}" cy="{}"/>
          </a:xfrm>
          <a:prstGeom prst="rect">
            <a:avLst/>
          </a:prstGeom>
          <a:noFill/>
        </p:spPr>
        <p:txBody>
          <a:bodyPr wrap="none" rtlCol="0" lIns="0" rIns="0" tIns="0" bIns="0">
            {fit}
          </a:bodyPr>
          <a:lstStyle/>
          <a:p>
            <a:r>
              <a:rPr lang="en-US" sz="{}"{}{}>
              <a:solidFill>
                {}
              </a:solidFill>
              <a:latin typeface="{}"/>
              </a:rPr>
              <a:t>{}</a:t>
            </a:r>
          </a:p>
        </p:txBody>
      </p:sp>
"#,
                    id,
                    id,
                    x_emu,
                    y_emu,
                    width_emu,
                    height_emu,
                    font_size_hpt,
                    bold_attr,
                    italic_attr,
                    color_xml,
                    escape_xml(font_family),
                    escape_xml(text)
                )
            }
            SlideElement::Rectangle {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
                fill_rgb,
                stroke_rgb,
                stroke_width_pt,
            } => {
                let fill_xml = if let Some(rgb) = fill_rgb {
                    format!(
                        r#"          <a:solidFill>
            {}
          </a:solidFill>
"#,
                        srgb_clr_xml(*rgb, alpha_pct)
                    )
                } else {
                    String::from("          <a:noFill/>\n")
                };

                let stroke_xml = if let Some(rgb) = stroke_rgb {
                    let width_emu = line_width_emu(*stroke_width_pt);
                    format!(
                        r#"          <a:ln w="{}">
            <a:solidFill>
              {}
            </a:solidFill>
          </a:ln>
"#,
                        width_emu,
                        srgb_clr_xml(*rgb, alpha_pct)
                    )
                } else {
                    String::new()
                };

                format!(
                    r#"      <p:sp>
        <p:nvSpPr>
          <p:cNvPr id="{}" name="Rectangle {}"/>
          <p:cNvSpPr/>
          <p:nvPr/>
        </p:nvSpPr>
        <p:spPr>
          <a:xfrm>
            <a:off x="{}" y="{}"/>
            <a:ext cx="{}" cy="{}"/>
          </a:xfrm>
          <a:prstGeom prst="rect">
            <a:avLst/>
          </a:prstGeom>
{}{}        </p:spPr>
        <p:txBody>
          <a:bodyPr/>
          <a:lstStyle/>
          <a:p/>
        </p:txBody>
      </p:sp>
"#,
                    id, id, x_emu, y_emu, width_emu, height_emu, fill_xml, stroke_xml
                )
            }
            SlideElement::Ellipse {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
                fill_rgb,
                stroke_rgb,
                stroke_width_pt,
            } => {
                let fill_xml = if let Some(rgb) = fill_rgb {
                    format!(
                        r#"          <a:solidFill>
            {}
          </a:solidFill>
"#,
                        srgb_clr_xml(*rgb, alpha_pct)
                    )
                } else {
                    String::from("          <a:noFill/>\n")
                };

                let stroke_xml = if let Some(rgb) = stroke_rgb {
                    let width_emu = line_width_emu(*stroke_width_pt);
                    format!(
                        r#"          <a:ln w="{}">
            <a:solidFill>
              {}
            </a:solidFill>
          </a:ln>
"#,
                        width_emu,
                        srgb_clr_xml(*rgb, alpha_pct)
                    )
                } else {
                    String::new()
                };

                format!(
                    r#"      <p:sp>
        <p:nvSpPr>
          <p:cNvPr id="{}" name="Ellipse {}"/>
          <p:cNvSpPr/>
          <p:nvPr/>
        </p:nvSpPr>
        <p:spPr>
          <a:xfrm>
            <a:off x="{}" y="{}"/>
            <a:ext cx="{}" cy="{}"/>
          </a:xfrm>
          <a:prstGeom prst="ellipse">
            <a:avLst/>
          </a:prstGeom>
{}{}        </p:spPr>
        <p:txBody>
          <a:bodyPr/>
          <a:lstStyle/>
          <a:p/>
        </p:txBody>
      </p:sp>
"#,
                    id, id, x_emu, y_emu, width_emu, height_emu, fill_xml, stroke_xml
                )
            }
            SlideElement::Line {
                x1_emu,
                y1_emu,
                x2_emu,
                y2_emu,
                stroke_rgb,
                stroke_width_pt,
            } => {
                let width_emu = line_width_emu(*stroke_width_pt);
                let flip_h = if x2_emu < x1_emu { " flipH=\"1\"" } else { "" };
                let flip_v = if y2_emu < y1_emu { " flipV=\"1\"" } else { "" };
                format!(
                    r#"      <p:cxnSp>
        <p:nvCxnSpPr>
          <p:cNvPr id="{}" name="Line {}"/>
          <p:cNvCxnSpPr/>
          <p:nvPr/>
        </p:nvCxnSpPr>
        <p:spPr>
          <a:xfrm{}{}>
            <a:off x="{}" y="{}"/>
            <a:ext cx="{}" cy="{}"/>
          </a:xfrm>
          <a:prstGeom prst="line">
            <a:avLst/>
          </a:prstGeom>
          <a:ln w="{}">
            <a:solidFill>
              {}
            </a:solidFill>
          </a:ln>
        </p:spPr>
      </p:cxnSp>
"#,
                    id,
                    id,
                    flip_h,
                    flip_v,
                    x1_emu.min(x2_emu),
                    y1_emu.min(y2_emu),
                    (x2_emu - x1_emu).abs(),
                    (y2_emu - y1_emu).abs(),
                    width_emu,
                    srgb_clr_xml(*stroke_rgb, alpha_pct)
                )
            }
            SlideElement::Image {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
                image_id,
                ..
            } => {
                format!(
                    r#"      <p:pic>
        <p:nvPicPr>
          <p:cNvPr id="{}" name="Picture {}"/>
          <p:cNvPicPr>
            <a:picLocks noChangeAspect="1"/>
          </p:cNvPicPr>
          <p:nvPr/>
        </p:nvPicPr>
        <p:blipFill>
          <a:blip r:embed="rId_{}"/>
          <a:stretch>
            <a:fillRect/>
          </a:stretch>
        </p:blipFill>
        <p:spPr>
          <a:xfrm>
            <a:off x="{}" y="{}"/>
            <a:ext cx="{}" cy="{}"/>
          </a:xfrm>
          <a:prstGeom prst="rect">
            <a:avLst/>
          </a:prstGeom>
        </p:spPr>
      </p:pic>
"#,
                    id, id, image_id, x_emu, y_emu, width_emu, height_emu
                )
            }
            SlideElement::FreeformPath {
                path_data,
                fill_rgb,
                stroke_rgb,
                stroke_width_pt,
            } => freeform_shape(
                id,
                path_data,
                *fill_rgb,
                *stroke_rgb,
                *stroke_width_pt,
                alpha_pct,
            )
            .unwrap_or_default(),
        }
    }

    fn generate_slide_rels(&self, slide: &PptxSlide) -> String {
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdLayout" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
"#,
        );

        for elem in &slide.elements {
            if let SlideElement::Image { image_id, .. } = elem.base() {
                xml.push_str(&format!(
                    r#"  <Relationship Id="rId_{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/{}.png"/>
"#,
                    image_id, image_id
                ));
            }
        }

        xml.push_str("</Relationships>");
        xml
    }
}

const SLIDE_MASTER: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldMaster xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:cSld>
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr/>
    </p:spTree>
  </p:cSld>
  <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
  <p:sldLayoutIdLst>
    <p:sldLayoutId id="2147483649" r:id="rIdLayout"/>
  </p:sldLayoutIdLst>
</p:sldMaster>"#;

const MASTER_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdLayout" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
  <Relationship Id="rIdTheme" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>
</Relationships>"#;

const SLIDE_LAYOUT: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldLayout xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" type="blank" preserve="1">
  <p:cSld name="Blank">
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr/>
    </p:spTree>
  </p:cSld>
  <p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
</p:sldLayout>"#;

const LAYOUT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdMaster" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#;

// DrawingML requires all twelve theme colors, both font collections and at
// least three entries in each of the four formatting style lists.
const THEME: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="zpdf">
  <a:themeElements>
    <a:clrScheme name="zpdf">
      <a:dk1><a:srgbClr val="000000"/></a:dk1>
      <a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="222222"/></a:dk2>
      <a:lt2><a:srgbClr val="EEEEEE"/></a:lt2>
      <a:accent1><a:srgbClr val="4472C4"/></a:accent1>
      <a:accent2><a:srgbClr val="ED7D31"/></a:accent2>
      <a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>
      <a:accent4><a:srgbClr val="FFC000"/></a:accent4>
      <a:accent5><a:srgbClr val="5B9BD5"/></a:accent5>
      <a:accent6><a:srgbClr val="70AD47"/></a:accent6>
      <a:hlink><a:srgbClr val="0000FF"/></a:hlink>
      <a:folHlink><a:srgbClr val="800080"/></a:folHlink>
    </a:clrScheme>
    <a:fontScheme name="zpdf">
      <a:majorFont><a:latin typeface="Arial"/><a:ea typeface=""/><a:cs typeface=""/></a:majorFont>
      <a:minorFont><a:latin typeface="Arial"/><a:ea typeface=""/><a:cs typeface=""/></a:minorFont>
    </a:fontScheme>
    <a:fmtScheme name="zpdf">
      <a:fillStyleLst>
        <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
        <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
        <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
      </a:fillStyleLst>
      <a:lnStyleLst>
        <a:ln w="6350"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>
        <a:ln w="12700"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>
        <a:ln w="19050"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>
      </a:lnStyleLst>
      <a:effectStyleLst>
        <a:effectStyle><a:effectLst/></a:effectStyle>
        <a:effectStyle><a:effectLst/></a:effectStyle>
        <a:effectStyle><a:effectLst/></a:effectStyle>
      </a:effectStyleLst>
      <a:bgFillStyleLst>
        <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
        <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
        <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
      </a:bgFillStyleLst>
    </a:fmtScheme>
  </a:themeElements>
</a:theme>"#;

/// Whether `ch` is allowed by XML 1.0 Fifth Edition §2.2 (`Char`).
///
/// Rust's `char` already excludes UTF-16 surrogates (`U+D800..=U+DFFF`) and
/// values above `U+10FFFF`, leaving control characters other than TAB/LF/CR
/// and the noncharacters `U+FFFE` and `U+FFFF` forbidden in XML 1.0 even as
/// numeric character references.
pub(crate) fn is_valid_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000D}'
            | '\u{0020}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if is_valid_xml_char(c) => out.push(c),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_entities() {
        assert_eq!(escape_xml("a<b&c>d"), "a&lt;b&amp;c&gt;d");
    }

    #[test]
    fn strips_xml_1_0_forbidden_chars_while_keeping_valid_range() {
        let input = "A\u{0000}\u{0008}\t\n\u{000B}\u{000C}\r\u{000E}\u{001F}B\u{D7FF}\u{E000}\u{FFFD}\u{FFFE}\u{FFFF}\u{10000}\u{20000}&<";
        let escaped = escape_xml(input);
        assert_eq!(
            escaped,
            "A\t\n\rB\u{D7FF}\u{E000}\u{FFFD}\u{10000}\u{20000}&amp;&lt;"
        );
        assert!(escaped.chars().all(is_valid_xml_char));
    }
}

/// Convert normalized opacity `0.0..=1.0` to OOXML `ST_PositiveFixedPercentage`
/// (`0..=100_000`, thousandths of a percent).
fn alpha_to_ooxml_pct(alpha: f32) -> u32 {
    if !alpha.is_finite() {
        return 0;
    }
    (alpha.clamp(0.0, 1.0) * 100_000.0).round() as u32
}

fn srgb_clr_xml(rgb: (u8, u8, u8), alpha_pct: u32) -> String {
    if alpha_pct >= 100_000 {
        format!(
            r#"<a:srgbClr val="{:02X}{:02X}{:02X}"/>"#,
            rgb.0, rgb.1, rgb.2
        )
    } else {
        format!(
            r#"<a:srgbClr val="{:02X}{:02X}{:02X}"><a:alpha val="{alpha_pct}"/></a:srgbClr>"#,
            rgb.0, rgb.1, rgb.2
        )
    }
}

/// Convert the SVG-style path data emitted by `SlideConverter::path_to_svg`
/// into a DrawingML custom-geometry shape. Coordinates in `path_data` are in
/// point space with y already flipped for PowerPoint.
fn freeform_shape(
    id: usize,
    path_data: &str,
    fill: Option<(u8, u8, u8)>,
    stroke: Option<(u8, u8, u8)>,
    stroke_width_pt: f64,
    alpha_pct: u32,
) -> Option<String> {
    #[derive(Clone, Copy)]
    enum Cmd {
        Move(f64, f64),
        Line(f64, f64),
        Cubic(f64, f64, f64, f64, f64, f64),
        Close,
    }

    let tokens: Vec<&str> = path_data.split_whitespace().collect();
    let mut cmds = Vec::new();
    let mut i = 0;
    let next_num = |i: &mut usize| -> Option<f64> {
        let value = tokens.get(*i)?.parse::<f64>().ok()?;
        if !value.is_finite() {
            return None;
        }
        *i += 1;
        Some(value)
    };
    while i < tokens.len() {
        match tokens[i] {
            "M" => {
                i += 1;
                cmds.push(Cmd::Move(next_num(&mut i)?, next_num(&mut i)?));
            }
            "L" => {
                i += 1;
                cmds.push(Cmd::Line(next_num(&mut i)?, next_num(&mut i)?));
            }
            "C" => {
                i += 1;
                cmds.push(Cmd::Cubic(
                    next_num(&mut i)?,
                    next_num(&mut i)?,
                    next_num(&mut i)?,
                    next_num(&mut i)?,
                    next_num(&mut i)?,
                    next_num(&mut i)?,
                ));
            }
            "Z" => {
                i += 1;
                cmds.push(Cmd::Close);
            }
            _ => return None,
        }
    }
    if cmds.is_empty() {
        return None;
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut include = |x: f64, y: f64| {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    };
    for cmd in &cmds {
        match *cmd {
            Cmd::Move(x, y) | Cmd::Line(x, y) => include(x, y),
            Cmd::Cubic(x1, y1, x2, y2, x, y) => {
                include(x1, y1);
                include(x2, y2);
                include(x, y);
            }
            Cmd::Close => {}
        }
    }
    if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
        return None;
    }
    let width = pt_to_emu((max_x - min_x).max(0.0));
    let height = pt_to_emu((max_y - min_y).max(0.0));
    let ext_w = width.max(1);
    let ext_h = height.max(1);
    let conv = |x: f64, y: f64| (pt_to_emu(x - min_x), pt_to_emu(y - min_y));

    let mut path = String::new();
    for cmd in &cmds {
        match *cmd {
            Cmd::Move(x, y) => {
                let (px, py) = conv(x, y);
                path.push_str(&format!(
                    "<a:moveTo><a:pt x=\"{px}\" y=\"{py}\"/></a:moveTo>"
                ));
            }
            Cmd::Line(x, y) => {
                let (px, py) = conv(x, y);
                path.push_str(&format!("<a:lnTo><a:pt x=\"{px}\" y=\"{py}\"/></a:lnTo>"));
            }
            Cmd::Cubic(x1, y1, x2, y2, x, y) => {
                let (ax, ay) = conv(x1, y1);
                let (bx, by) = conv(x2, y2);
                let (cx, cy) = conv(x, y);
                path.push_str(&format!(
                    "<a:cubicBezTo><a:pt x=\"{ax}\" y=\"{ay}\"/><a:pt x=\"{bx}\" y=\"{by}\"/><a:pt x=\"{cx}\" y=\"{cy}\"/></a:cubicBezTo>"
                ));
            }
            Cmd::Close => path.push_str("<a:close/>"),
        }
    }

    let fill_xml = match fill {
        Some(rgb) => format!(
            "<a:solidFill>{}</a:solidFill>",
            srgb_clr_xml(rgb, alpha_pct)
        ),
        None => "<a:noFill/>".to_string(),
    };
    let line_xml = match stroke {
        Some(rgb) => format!(
            "<a:ln w=\"{}\"><a:solidFill>{}</a:solidFill></a:ln>",
            line_width_emu(stroke_width_pt),
            srgb_clr_xml(rgb, alpha_pct)
        ),
        None => "<a:ln><a:noFill/></a:ln>".to_string(),
    };
    let off_x = pt_to_emu(min_x);
    let off_y = pt_to_emu(min_y);

    Some(format!(
        r#"      <p:sp>
        <p:nvSpPr>
          <p:cNvPr id="{id}" name="Freeform {id}"/>
          <p:cNvSpPr/>
          <p:nvPr/>
        </p:nvSpPr>
        <p:spPr>
          <a:xfrm>
            <a:off x="{off_x}" y="{off_y}"/>
            <a:ext cx="{ext_w}" cy="{ext_h}"/>
          </a:xfrm>
          <a:custGeom>
            <a:avLst/><a:gdLst/><a:ahLst/><a:cxnLst/>
            <a:rect l="0" t="0" r="{ext_w}" b="{ext_h}"/>
            <a:pathLst><a:path w="{ext_w}" h="{ext_h}">{path}</a:path></a:pathLst>
          </a:custGeom>
          {fill_xml}
          {line_xml}
        </p:spPr>
      </p:sp>
"#
    ))
}

fn pt_to_emu(pt: f64) -> i64 {
    (pt * 12700.0).round() as i64
}

/// The thinnest line drawn for a stroke: 0.25 pt, PowerPoint's minimum.
const HAIRLINE_EMU: i64 = 3175;

/// DrawingML line width for a PDF stroke width. PDF's 0 (and anything
/// thinner than a device pixel) is a hairline that must stay visible
/// (ISO 32000-1 §8.4.3.2), so widths never drop below [`HAIRLINE_EMU`].
fn line_width_emu(stroke_width_pt: f64) -> i64 {
    pt_to_emu(stroke_width_pt).max(HAIRLINE_EMU)
}

#[cfg(test)]
mod freeform_tests {
    use super::*;

    #[test]
    fn freeform_path_becomes_custom_geometry() {
        let shape = freeform_shape(
            7,
            "M 10 10 L 30 10 C 35 10 40 15 40 20 Z",
            Some((255, 0, 0)),
            Some((0, 0, 0)),
            1.0,
            100_000,
        )
        .expect("shape");
        assert!(shape.contains("<a:custGeom>"), "{shape}");
        assert!(shape.contains("<a:moveTo>"), "{shape}");
        assert!(shape.contains("<a:lnTo>"), "{shape}");
        assert!(shape.contains("<a:cubicBezTo>"), "{shape}");
        assert!(shape.contains("<a:close/>"), "{shape}");
        assert!(shape.contains("val=\"FF0000\""), "{shape}");
        assert!(!shape.contains("<a:alpha"), "{shape}");

        let translucent = freeform_shape(
            8,
            "M 10 10 L 30 10 L 30 20 Z",
            Some((0, 0, 255)),
            None,
            0.0,
            50_000,
        )
        .expect("translucent shape");
        assert!(
            translucent.contains(r#"<a:srgbClr val="0000FF"><a:alpha val="50000"/></a:srgbClr>"#),
            "{translucent}"
        );
    }

    #[test]
    fn malformed_path_data_is_skipped() {
        assert!(freeform_shape(1, "M 10", None, None, 0.0, 100_000).is_none());
        assert!(freeform_shape(1, "garbage", None, None, 0.0, 100_000).is_none());
    }
}
