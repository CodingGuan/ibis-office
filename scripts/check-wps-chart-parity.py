#!/usr/bin/env python3
"""Check chart-only DOCX files against the PNGs in their desktop WPS HTML exports.

Each chart must have at most 2% different RGB pixels and luminance SSIM of at
least 0.99 on white, and also on black when either PNG has transparency.
Alpha differences are measured separately, including for blank references.
MAE is reported as a percentage of the channel range.
The report includes each threshold shortfall and the image region with the
most different pixels. Region and bounding box coordinates use the PNG canvas.
Requires Pillow, NumPy and OpenCV (opencv-python-headless). Run with --help
for input layout and report options.
"""
import argparse
import base64
import csv
import io
import os
from concurrent.futures import ThreadPoolExecutor
from html.parser import HTMLParser
from pathlib import Path
import subprocess
from urllib.parse import unquote
from xml.etree import ElementTree
from zipfile import BadZipFile, ZipFile

import cv2
import numpy as np
from PIL import Image

WORD = '{http://schemas.openxmlformats.org/wordprocessingml/2006/main}'
CHART = '{http://schemas.openxmlformats.org/drawingml/2006/chart}'
CHART_EX = '{http://schemas.microsoft.com/office/drawing/2014/chartex}'
REL = '{http://schemas.openxmlformats.org/officeDocument/2006/relationships}'
COMPAT = '{http://schemas.openxmlformats.org/markup-compatibility/2006}'
PNG_DATA = 'data:image/png;base64,'
MAX_DIFFERENT_PERCENT = 2
MIN_SSIM = 0.99
LUMINANCE_WEIGHTS = np.array([0.299, 0.587, 0.114])


class ImageSources(HTMLParser):
    def __init__(self, html):
        super().__init__()
        self.sources = []
        self.feed(html.read_text(encoding='utf-8'))
        self.close()

    def handle_starttag(self, tag, attrs):
        if tag == 'img':
            self.sources.append(dict(attrs)['src'])


def chart_parts(docx):
    """List chart relationship targets in document order, using the active drawing."""
    with ZipFile(docx) as package:
        document = ElementTree.fromstring(package.read('word/document.xml'))
        for alternate in document.iter(COMPAT + 'AlternateContent'):
            if alternate.find(COMPAT + 'Choice') is not None:
                for fallback in alternate.findall(COMPAT + 'Fallback'):
                    alternate.remove(fallback)
        relationships = {
            node.attrib['Id']: node.attrib['Target']
            for node in ElementTree.fromstring(package.read('word/_rels/document.xml.rels'))
        }
        parts = []
        for drawing in document.iter(WORD + 'drawing'):
            charts = [node for node in drawing.iter() if node.tag in (CHART + 'chart', CHART_EX + 'chart')]
            if len(charts) != 1:
                raise ValueError('expected exactly one chart per active drawing')
            parts.append(relationships[charts[0].attrib[REL + 'id']])
        if not parts:
            raise ValueError('no charts found')
        return parts


def read_png(source):
    with Image.open(source) as image:
        if image.format != 'PNG':
            raise ValueError('expected PNG')
        return image.convert('RGBA')


def composite(rgba, background):
    return Image.alpha_composite(Image.new('RGBA', rgba.size, background), rgba).convert('RGB')


def structural_similarity(reference, rendered):
    """Mean luminance SSIM over valid windows, at the original pixel resolution."""
    ref = np.einsum('ijk,k->ij', reference, LUMINANCE_WEIGHTS)
    actual = np.einsum('ijk,k->ij', rendered, LUMINANCE_WEIGHTS)
    # Wang et al.'s 11 × 11 Gaussian window and population covariance.
    # Use a smaller odd window if either image dimension is below 11.
    radius = min(5, (min(ref.shape) - 1) // 2)
    window = 2 * radius + 1
    valid = slice(radius, -radius if radius else None)

    def local_mean(image):
        return cv2.GaussianBlur(image, (window, window), 1.5)[valid, valid]

    ref_mean = local_mean(ref)
    actual_mean = local_mean(actual)
    ref_mean_sq = ref_mean ** 2
    actual_mean_sq = actual_mean ** 2
    mean_product = ref_mean * actual_mean
    ref_variance = local_mean(ref ** 2) - ref_mean_sq
    actual_variance = local_mean(actual ** 2) - actual_mean_sq
    covariance = local_mean(ref * actual) - mean_product
    c1 = (0.01 * 255) ** 2
    c2 = (0.03 * 255) ** 2
    luminance = (2 * mean_product + c1) / (ref_mean_sq + actual_mean_sq + c1)
    structure_and_contrast = (2 * covariance + c2) / (ref_variance + actual_variance + c2)
    return float(np.mean(luminance * structure_and_contrast))


def compare(reference, rendered):
    if reference.size != rendered.size:
        return {'status': 'size_mismatch'}
    ref = np.asarray(reference, dtype=np.int16)
    actual = np.asarray(rendered, dtype=np.int16)
    difference = np.abs(ref - actual)
    total = reference.width * reference.height
    mismatch = np.any(difference, axis=2)
    different = int(np.count_nonzero(mismatch))
    mae_percent = float(difference.mean()) * 100 / 255
    ssim = structural_similarity(ref, actual)
    # Use unrounded measurements when deciding acceptance.
    pixel_pass = different * 100 <= MAX_DIFFERENT_PERCENT * total
    ssim_pass = ssim >= MIN_SSIM
    if pixel_pass and ssim_pass:
        status = 'pass'
    elif pixel_pass:
        status = 'ssim_mismatch'
    elif ssim_pass:
        status = 'pixel_mismatch'
    else:
        status = 'pixel_and_ssim_mismatch'
    percent = 100 * different / total
    result = dict(status=status, pixels=total, mismatch=different,
                  mismatch_percent=f'{percent:.6f}',
                  mae_percent=f'{mae_percent:.9f}', ssim=f'{ssim:.9f}',
                  pixel_gap_pp=f'{max(0.0, percent - MAX_DIFFERENT_PERCENT):.9f}',
                  pixel_gap_count=max(0, different - (total * MAX_DIFFERENT_PERCENT) // 100),
                  ssim_gap=f'{max(0.0, MIN_SSIM - ssim):.12f}')
    if different:
        ys = np.flatnonzero(mismatch.any(axis=1))
        xs = np.flatnonzero(mismatch.any(axis=0))
        result['mismatch_bounds'] = f'{xs[0]},{ys[0]},{xs[-1] + 1},{ys[-1] + 1}'
        regions = (
            (f'{vertical}_{horizontal}', int(np.count_nonzero(tile)))
            for vertical, band in zip(('top', 'middle', 'bottom'), np.array_split(mismatch, 3), strict=True)
            for horizontal, tile in zip(('left', 'center', 'right'), np.array_split(band, 3, axis=1), strict=True)
        )
        region, count = max(regions, key=lambda item: item[1])
        result.update(dominant_region=region, dominant_region_share_percent=f'{100 * count / different:.6f}')
    return result


def alpha_kind(alpha):
    minimum, maximum = alpha.getextrema()
    if maximum == 0:
        return 'fully_transparent'
    if minimum == 255:
        return 'opaque'
    return 'has_transparency'


def compare_pngs(reference, rendered):
    ref_alpha = reference.getchannel('A')
    actual_alpha = rendered.getchannel('A')
    ref_values = np.asarray(ref_alpha, dtype=np.int16)
    actual_values = np.asarray(actual_alpha, dtype=np.int16)
    reference_alpha = alpha_kind(ref_alpha)
    rendered_alpha = alpha_kind(actual_alpha)
    same_size = reference.size == rendered.size
    result = dict(
        size_status='match' if same_size else 'mismatch',
        reference_alpha=reference_alpha,
        rendered_alpha=rendered_alpha,
        reference_visible_percent=f'{100 * np.count_nonzero(ref_values) / ref_values.size:.6f}',
        rendered_visible_percent=f'{100 * np.count_nonzero(actual_values) / actual_values.size:.6f}',
    )
    if same_size:
        difference = np.abs(ref_values - actual_values)
        different = int(np.count_nonzero(difference))
        result.update(pixels=difference.size, alpha_mismatch=different,
                      alpha_mismatch_percent=f'{100 * different / difference.size:.6f}',
                      alpha_mae_percent=f'{float(difference.mean()) * 100 / 255:.9f}')
    if reference_alpha == 'fully_transparent':
        result.update(status='blank_reference', detail='WPS PNG is fully transparent')
        return result
    if not same_size:
        result['status'] = 'size_mismatch'
        return result

    white = compare(composite(reference, 'white'), composite(rendered, 'white'))
    result.update(white, white_status=white['status'])
    if reference_alpha != 'opaque' or rendered_alpha != 'opaque':
        black = compare(composite(reference, 'black'), composite(rendered, 'black'))
        result.update((f'black_{key}', value) for key, value in black.items() if key != 'pixels')
        if result['status'] == 'pass' and black['status'] != 'pass':
            result['status'] = 'black_appearance_mismatch'
    return result


def inspect(docx, args):
    rows = []
    work = args.report / docx.stem
    wps_html = args.wps / docx.stem / (docx.stem + '.html')
    try:
        parts = chart_parts(docx)
        rows = [dict(document=docx.name, chart=i, part=part) for i, part in enumerate(parts, 1)]
        refs = ImageSources(wps_html).sources
        if len(refs) != len(parts):
            raise ValueError(f'WPS HTML has {len(refs)} images for {len(parts)} DOCX charts')
        if args.ibis is not None:
            work.mkdir()
            command = [str(args.ibis), '--export', 'html', '--out-dir', str(work), str(docx)]
            with (work / 'render.log').open('wb') as log:
                subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, timeout=600, check=True)
        else:
            work = args.exports / docx.stem
        actuals = ImageSources(work / (docx.stem + '.html')).sources
        if len(actuals) != len(parts):
            raise ValueError(f'ibisOffice HTML has {len(actuals)} images for {len(parts)} DOCX charts')
        for row, ref, actual in zip(rows, refs, actuals, strict=True):
            try:
                path = wps_html.parent / unquote(ref)
                row['wps_png'] = str(path)
                if not actual.startswith(PNG_DATA):
                    raise ValueError('ibisOffice image is not a PNG data URI')
                reference = read_png(path)
                rendered = read_png(io.BytesIO(base64.b64decode(actual[len(PNG_DATA):], validate=True)))
                row.update(wps_width=reference.width, wps_height=reference.height,
                           ibis_width=rendered.width, ibis_height=rendered.height)
                row.update(compare_pngs(reference, rendered))
            except (OSError, ValueError) as error:
                row.update(status='error', detail=str(error))
    except (OSError, ValueError, KeyError, ElementTree.ParseError, BadZipFile, subprocess.SubprocessError) as error:
        if not rows:
            rows = [dict(document=docx.name)]
        for row in rows:
            row.update(status='error', detail=str(error))
    print(f'{docx.name}: {sum(row["status"] == "pass" for row in rows)}/{len(rows)} passed', flush=True)
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    inputs = parser.add_mutually_exclusive_group(required=True)
    inputs.add_argument('--ibis', type=Path, help='path to the ibisOffice executable')
    inputs.add_argument('--exports', type=Path, help='reuse existing ibisOffice HTML exports under <DOCX stem>/')
    parser.add_argument('--docx', type=Path, required=True, help='directory of chart-only DOCX files')
    parser.add_argument('--wps', type=Path, required=True, help='directory containing <DOCX stem>/<DOCX stem>.html')
    parser.add_argument('--report', type=Path, required=True, help='new directory for the report and ibisOffice exports')
    parser.add_argument('--jobs', type=int, default=4, help='number of concurrent document exports')
    args = parser.parse_args()
    docs = sorted(args.docx.resolve().glob('*.docx'))
    args.wps = args.wps.resolve()
    args.report = args.report.resolve()
    if not docs or not args.wps.is_dir():
        parser.error('provide a DOCX directory and its WPS export directory')
    if args.ibis is not None:
        args.ibis = args.ibis.resolve()
        if not os.access(args.ibis, os.X_OK) or not args.ibis.is_file():
            parser.error('--ibis must be an executable file')
    elif not args.exports.is_dir():
        parser.error('--exports must be a directory')
    if args.jobs < 1:
        parser.error('--jobs must be positive')
    args.report.mkdir(parents=True)
    # The document pool already parallelizes image analysis.
    cv2.setNumThreads(1)
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        rows = [row for document in pool.map(lambda docx: inspect(docx, args), docs) for row in document]
    appearance = ('mismatch', 'mismatch_percent', 'mae_percent', 'ssim', 'pixel_gap_pp', 'pixel_gap_count',
                  'ssim_gap', 'mismatch_bounds', 'dominant_region', 'dominant_region_share_percent')
    fields = ('document', 'chart', 'part', 'status', 'size_status', 'wps_width', 'wps_height', 'ibis_width', 'ibis_height',
              'pixels', 'white_status', *appearance, 'black_status', *(f'black_{key}' for key in appearance),
              'reference_alpha', 'rendered_alpha', 'reference_visible_percent', 'rendered_visible_percent',
              'alpha_mismatch', 'alpha_mismatch_percent', 'alpha_mae_percent', 'wps_png', 'detail')
    with (args.report / 'metrics.csv').open('w', encoding='utf-8', newline='') as report:
        writer = csv.DictWriter(report, fields)
        writer.writeheader()
        writer.writerows(rows)
    passed = sum(row['status'] == 'pass' for row in rows)
    same_size = sum('ssim' in row for row in rows)
    pixel_passed = sum(row.get('white_status') in ('pass', 'ssim_mismatch') for row in rows)
    ssim_passed = sum(row.get('white_status') in ('pass', 'pixel_mismatch') for row in rows)
    black_compared = sum('black_status' in row for row in rows)
    black_passed = sum(row.get('black_status') == 'pass' for row in rows)
    alpha_compared = sum('alpha_mismatch' in row for row in rows)
    alpha_identical = sum(row.get('alpha_mismatch') == 0 for row in rows)
    size_mismatches = sum(row.get('size_status') == 'mismatch' for row in rows)
    errors = sum(row['status'] == 'error' for row in rows)
    blanks = sum(row['status'] == 'blank_reference' for row in rows)
    print(f'{passed}/{len(rows)} passed both thresholds on all required backgrounds; '
          f'{same_size} compared on white ({pixel_passed} pixel passes, {ssim_passed} SSIM passes); '
          f'{black_passed}/{black_compared} passed on black; {alpha_identical}/{alpha_compared} exact Alpha matches; '
          f'{size_mismatches} size mismatches; {blanks} blank references; {errors} errors')
    return 1 if passed != len(rows) else 0


if __name__ == '__main__':
    raise SystemExit(main())
