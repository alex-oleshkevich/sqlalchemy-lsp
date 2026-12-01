"""Models whose primary key is inherited from a base class in another module."""
import sqlalchemy as sa
from sqlalchemy import UniqueConstraint
from sqlalchemy.orm import Mapped, mapped_column, relationship

from database import Model


class User(Model):
    __tablename__ = "users"

    name: Mapped[str] = mapped_column(sa.String(64))
    posts: Mapped[list["Post"]] = relationship(back_populates="author")


class Post(Model):
    __tablename__ = "posts"
    # `created_at` is inherited from `database.WithTimestamps` via `database.Model`.
    __table_args__ = (UniqueConstraint("author_id", "created_at", name="uq_posts_author_created"),)

    author_id: Mapped[int] = mapped_column(sa.ForeignKey("users.id"))
    author: Mapped["User"] = relationship(back_populates="posts")
