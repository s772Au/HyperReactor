# MOT17 real trajectory motion diagnostic

This public summary reports a bounded real-trajectory diagnostic for HyperReactor motion prediction. The run used only MOT17-02-FRCNN ground-truth annotations and retained no images. MOTChallenge terms and citation requirements apply.

## Configuration

- 53 track identities and 9,340 history/forecast windows
- Eight observed positions predict four future positions
- Two GPUHub runs with a residual forecaster and a constant-velocity baseline
- Read-only specialist observation output with `execution_authorized=false`

| server | residual ADE (px) | residual FDE (px) | constant-velocity ADE (px) | constant-velocity FDE (px) |
| --- | ---: | ---: | ---: | ---: |
| GPUHub-A | 2.987 | 4.601 | 1.424 | 2.388 |
| GPUHub-B | 3.210 | 4.816 | 1.203 | 2.044 |

The residual formulation removed the catastrophic absolute-coordinate error from the first attempt, but it still did not exceed constant velocity. This is a real-data diagnostic and baseline comparison, not evidence that the learned forecaster is ready for deployment. Calibration, camera geometry and broader sequence coverage remain open work.
