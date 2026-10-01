"""`from sqlalchemy import orm` then `orm.mapped_column` / `orm.relationship`."""
from sqlalchemy import ForeignKey, orm


class Base(orm.DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: orm.Mapped[int] = orm.mapped_column(primary_key=True)
    posts: orm.Mapped[list["Post"]] = orm.relationship(back_populates="author")


class Post(Base):
    __tablename__ = "posts"
    id: orm.Mapped[int] = orm.mapped_column(primary_key=True)
    author_id: orm.Mapped[int] = orm.mapped_column(ForeignKey("users.id"))
    author: orm.Mapped[User] = orm.relationship(back_populates="posts", lazy="raise")
