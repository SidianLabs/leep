### CI runs on review refs without a pull request
- **Changed.** The Linux workflow's `test` and `crash` jobs also run on
  pushes to `review/**`. A newer push to a review ref cancels its older run.
