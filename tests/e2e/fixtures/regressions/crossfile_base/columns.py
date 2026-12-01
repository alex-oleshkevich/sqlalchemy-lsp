"""Reusable column aliases, defined apart from the models that use them."""
import typing

import sqlalchemy as sa
from sqlalchemy.orm import mapped_column

IntPk = typing.Annotated[int, mapped_column(sa.Integer, primary_key=True, autoincrement=True)]
