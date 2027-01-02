# Delta for worker-runtime

## ADDED Requirements

### Requirement: Python Modules of the MLX Engine
The worker SHALL start `mlx-lm` in such a way that Python imports no module from the worker's cache, with every version of Python that `mlx-lm` can run on.

#### Scenario: A file named like a module of Python
- **WHEN** a worker starts `mlx-lm` while the folder of its starter script in the cache also contains `inspect.py`
- **THEN** that file SHALL NOT run, and the model SHALL load
